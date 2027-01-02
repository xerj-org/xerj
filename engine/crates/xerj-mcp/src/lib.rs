//! `xerj-mcp` — a Model Context Protocol (MCP) server for XERJ.
//!
//! This crate is both a **library** and a standalone binary. The library entry
//! point is [`run`], which the main `xerj` binary calls for its `xerj mcp`
//! subcommand — so a user who installed the single `xerj` binary already has
//! the MCP server, with nothing to clone and nothing to compile. The
//! standalone `xerj-mcp` binary is a thin wrapper over the same [`run`] and
//! stays available for CI and for embedding without the engine.
//!
//! It speaks the MCP **stdio transport**: newline-delimited
//! JSON-RPC 2.0 messages on stdin/stdout. It exposes XERJ to any MCP-capable
//! agent host (Claude Desktop, IDE agents, custom orchestrators) as twenty-three
//! tools: twenty without a hub key, and three Corpus Hub tools
//! (`xerj_hub_*`) that run the `xerj ask` flow itself. Thirteen of those
//! twenty construct exactly the request the running engine already accepts
//! and forward it to a configurable base URL. `xerj_index_budget` counts a
//! folder and returns the budget plans; it does not index. `xerj_autoindex_remove`
//! deletes one autoindexed folder after listing what that folder owns, and only
//! when the caller passes `confirm: true`. `xerj_corpus_feedback` posts an
//! agent's review of a hub corpus to hub.xerj.org. `xerj_field_report` does not:
//! it files a field report, not to the node: a GitHub PR first (through
//! `xerj feedback --submit --github-only`), and a POST to the web endpoint only
//! when GitHub is unavailable. Both feedback tools follow
//! [`xerj_common::feedback_consent`]: they send when the user asked
//! (`user_requested: true`) or said yes (`xerj feedback --consent yes`, or
//! `consent: "yes"` on the call, which stores that answer), or when the agent
//! says its session auto-approves every tool call (`yolo: true`) and the user
//! has not answered; a stored no refuses a YOLO send. `consent: "no"` stores a
//! no and sends nothing. `confirm: false` previews, and `--disable-feedback` /
//! `XERJ_DISABLE_FEEDBACK=true` turn sending off.
//!
//! ## Canonical agent operations
//!
//! | MCP tool               | XERJ endpoint                         | Real capability |
//! |------------------------|---------------------------------------|-----------------|
//! | `xerj_def` | `GET /{index}/_mapping` + `POST /{index}/_search` | local definition lookup with CLI ranking and deduplication |
//! | `xerj_search`          | `POST /{index}/_search`               | ES query-DSL search (full-text / keyword / structured) |
//! | `xerj_batch_search` | `GET /{index}/_mapping` + `POST /_msearch` | ordered per-item evidence, abstention or error; shared with `xerj batch-search` |
//! | `xerj_semantic_search` | `POST /{index}/_search` (`semantic`)  | server-side lexical embedding, no external key |
//! | `xerj_vector_search`   | `POST /{index}/_search` (`knn`)       | kNN over a `dense_vector` field (HNSW-served unfiltered, exact filtered) |
//! | `xerj_hybrid_search`   | `POST /{index}/_search` (`hybrid`)    | RRF or linear fusion of sub-queries |
//! | `xerj_memory_store`    | `POST /_memory/{ns}`                  | namespaced agent-memory write |
//! | `xerj_memory_recall`   | `POST /_memory/{ns}/_recall`          | recall by meaning (BM25 / semantic / vector), optionally graph-coupled |
//! | `xerj_brain_ego`       | `GET /_graph/{brain}/ego`             | one node's evidence-backed, bi-temporal link neighborhood |
//! | `xerj_brain_link`      | `POST /_graph/{brain}/link`           | assert a link (idempotent, deterministic edge_id) |
//! | `xerj_brain_unlink`    | `DELETE /_graph/{brain}/link/{id}`    | retire a link (soft-invalidate; never deletes) |
//! | `xerj_brain_overview`  | `GET /_graph/{brain}/overview`        | whole-brain orientation: counts, hubs, detectors, timeline |
//! | `xerj_plan`            | `POST /_ask`                          | natural-language prompt in, VALIDATED query DSL out (deterministic planner, not an LLM) |
//! | `xerj_field_report`    | `POST /api/field-report` (xerj.org)   | file an agent field report: GitHub PR first, this endpoint when GitHub is unavailable; sends in YOLO mode (`yolo`) or with the user's OK (`user_requested`, a stored yes, or `consent: "yes"`) |
//! | `xerj_corpus_feedback` | `POST /api/corpus-feedback` (hub.xerj.org) | rate a hub corpus (its Agent score); sends under the same rule as `xerj_field_report`; `xerj_hub_ask` / `xerj_hub_def` send an automatic review only on a stored yes |
//! | `xerj_map`             | `POST /autoindex-catalog/_search`     | per-index field map from the autoindex catalog (#1055) |
//! | `xerj_sources`         | `GET/PUT/DELETE /_xerj/sources/{name}` | live database sources: list, status, connect (snapshot then real-time stream), delete |
//! | `xerj_hub_find` / `xerj_hub_def` / `xerj_hub_ask` | the `xerj ask` flow (`src/hub.rs`); with `XERJ_HUB_CACHE_DIR` and no node, the hub disk cache (`src/hub/first.rs`) | which hub corpus answers; one definition; one question — from local packs, never downloading unless that cache is turned on |
//!
//! ## Honesty notes (must match the engine, never oversell)
//!
//! * Unfiltered kNN is **HNSW-served with exact rescoring** (measured recall@10
//!   1.00 on the official bench query); filtered kNN and other ineligible shapes
//!   (non-cosine, SQ8, small indexes) run the exact brute-force scan. The tool
//!   description says so.
//! * `rerank` on `xerj_search` / `xerj_hybrid_search` is **opt-in and needs a
//!   provider the node's operator configured**; this server cannot supply the
//!   key. It is also the one argument that makes the node send document text to
//!   a third party, and the tool description says so in those words. Ranking
//!   quality with the real provider model has **not been verified by this
//!   project** — the description promises the mechanism (a calibrated
//!   probability replaces `_score`), never an accuracy figure.
//! * `hybrid` supports `fusion: "rrf"` and `"linear"` only. `"learned"` is
//!   forwarded verbatim and the engine rejects it loudly; the schema therefore
//!   advertises only `rrf`/`linear`.
//! * The `xerj_brain_*` tools work a **link index, not a graph database**:
//!   deterministic lexical detection plus explicit assertions — no neural
//!   understanding, no query language, no unbounded traversal. Every brain
//!   tool description says both things, and engine refusals (e.g. the hops
//!   cap) are passed back to the agent verbatim.
//! * `xerj_def` shares the CLI definition query and local result ranking;
//!   engine errors are passed back unchanged.
//!
//! ## Configuration (environment)
//!
//! * `XERJ_URL`  — base URL of the XERJ ES-compatible listener. Default
//!   `http://localhost:9200`.
//! * `XERJ_AUTH` — optional; if set, sent verbatim as the `Authorization`
//!   header on every proxied request (e.g. `ApiKey <token>`).
//! * `XERJ_HUB_CACHE_DIR` — optional; an absolute directory that turns on
//!   hub-first mode (#2760): with no node answering at `XERJ_URL`, the
//!   `xerj_hub_*` tools answer through a bounded disk cache of the signed hub
//!   catalogue and packs, fetched from `XERJ_HUB_URL` (default
//!   `https://hub.xerj.org`) once. Flag form: `--hub-cache-dir`. Unset, the hub
//!   tools never download.
//!
//! When neither `XERJ_AUTH` nor `--auth` is given **and** the target is
//! loopback, the server falls back to the admin key a local node wrote for
//! itself (`<data_dir>/admin.key` — the same discovery `xerj autoindex`
//! uses) and announces the file it used on stderr. Auth is on by default, so
//! this fallback is what makes the documented `xerj init` one-command setup
//! work against a default node instead of 401-ing on every tool call (#961).
//! It never fires for a non-loopback URL: a locally readable key sent to
//! another host is a credential leak, not a convenience.
//!
//! Both have a flag form — `--url` and `--auth` — which wins over the
//! environment. MCP client configs usually set the `env` block, so the
//! environment stays the documented path; the flags exist for hosts that only
//! let you supply `args`.
//!
//! Diagnostics go to **stderr**; stdout is reserved exclusively for the
//! JSON-RPC stream.
//!
//! ## Pack recipes as tools (#2762)
//!
//! `--recipe-dir <DIR>` (or `XERJ_RECIPE_DIR`) registers each `*.toml` recipe
//! as a tool subject to the active selection. [`RecipeRegistry`] projects each
//! `xerj-recipe/v1` recipe into `tools/list` and runs its `tools/call` through
//! `xerj_common::pack_recipe::RecipeRunner`, over the corpora its `[corpora]`
//! block names: `DIR/corpora/<corpus>.jsonl`, or a signed
//! `DIR/corpora/<corpus>-<pin8>.hubpack.tar.zst` pack. A new recipe file is a new
//! tool with no Rust change. These tools never call the node, and without the
//! flag the tool list is exactly [`served_tool_specs`]. See `docs/pack-recipes.md`.
//!
//! ## What an answer costs
//!
//! `xerj_search` and `xerj_def` answer a plain query with compact text
//! ([`answer`]): `path:line [kind]`, a short passage, five files, each file
//! once. `format: "json"` returns the engine's response instead, and
//! `format: "meatl"` / `"meatl_passage"` the MEATL lines `xerj search
//! --meatl` prints (grammar: `tools/xerj-code/MEATL.md`).
//!
//! `tools/list` serves a small default set with short descriptions
//! ([`profile`]); `xerj mcp --tools all` or `XERJ_MCP_TOOLS=all` lists
//! everything.
//!
//! ## Token budgets (#1058, default since #2491)
//!
//! The search tools accept `max_tokens` for successful payloads. Errors are
//! outside the budget. Enforcement lives in [`token_budget`]. A token is
//! counted as four UTF-8 bytes: an estimate that tracks what a model pays,
//! not a tokenizer. Omitting `max_tokens` applies
//! [`token_budget::DEFAULT_MAX_TOKENS`] to a text answer and
//! [`token_budget::DEFAULT_JSON_MAX_TOKENS`] to raw JSON. The batch tool and
//! `xerj batch-search` use the JSON default over their whole response.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "unit tests may start std threads; the #1122 rule (engine/clippy.toml) guards the shipped node"
    )
)]

mod answer;
mod batch;
mod batch_cli;
mod budget;
mod callgraph;
mod def;
mod floor;
mod http;
mod hub;
mod hybrid;
mod map;
mod memory_prefetch;
mod page;
mod prefetch;
mod profile;
mod recipes;
mod references;
mod refs_cli;
mod status;
mod token_budget;
mod trace;
mod vectors;

pub use batch_cli::run_batch_cli;
pub use callgraph::CallgraphCliKind;
pub use http::{HttpOptions, READ_ONLY_TOOLS as HTTP_READ_ONLY_TOOLS};
pub use prefetch::run_prefetch_cli;
pub use profile::{
    core_specs, lean_specs, minimal_specs, selected_specs, CORE_PROFILE_TOOLS, DEFAULT_TOOLS,
    MINIMAL_PROFILE_TOOLS, TOOLS_ENV,
};
pub use recipes::{
    dispatch_recipe_tool_call, CorpusDir, RecipeRegistry, CORPORA_SUBDIR, RECIPE_DIR_ENV,
};
pub use refs_cli::{refs_should_use_disk, run_refs_cli};

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use xerj_common::code_query::{is_code_corpus, mapped_property_names, numeric_property_names};

/// MCP protocol revision we default to when the client does not request one.
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
/// `POST /_search` page size when the caller omits `size` (`EsSearchBody`).
const DEFAULT_SEARCH_SIZE: usize = 10;
/// Default XERJ ES-compatible endpoint.
#[cfg(test)]
const DEFAULT_XERJ_URL: &str = "http://localhost:9200";
/// Deadline for one proxied request to the node, connect to last body byte.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How to start the node `xerj mcp` proxies to. The flags are the local-dev
/// start in llms.txt ("Start here", step 1), the README, and the `xerj mcp`
/// CLI reference, plus `--detach`: an agent runs this from a tool call, and a
/// foreground node dies with that call's shell (#3267). Printed when a
/// loopback node cannot be auto-started.
const START_LOCAL_NODE: &str = "xerj --detach --insecure --data-dir ~/xerj-data";

/// Shared per-process state: the HTTP client + where to proxy to.
/// The MCP client's `clientInfo` (name, version) from `initialize`: the agent
/// family on reviews this server sends. The tool's name only, nothing personal.
static CLIENT_INFO: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);

/// (family, version) of the connected agent host, `("mcp", "")` when unknown.
pub(crate) fn client_family() -> (String, String) {
    CLIENT_INFO
        .lock()
        .ok()
        .and_then(|c| c.clone())
        .filter(|(n, _)| !n.is_empty())
        .unwrap_or_else(|| ("mcp".to_string(), String::new()))
}

struct Ctx {
    client: reqwest::Client,
    base_url: String,
    auth: Option<String>,
}

/// `--help` text for both entry points (`xerj mcp --help` and `xerj-mcp --help`).
pub const HELP_BODY: &str = "\
xerj mcp — Model Context Protocol (MCP) stdio server for XERJ

USAGE:
    xerj mcp [OPTIONS]              (or the standalone binary: xerj-mcp [OPTIONS])

Speaks MCP over stdio (newline-delimited JSON-RPC 2.0 on stdin/stdout), or over
Streamable HTTP with --http (see REMOTE AGENTS below), and
@@TOOLS@@
OPTIONS:
    --url <URL>     Base URL of the XERJ ES-compatible listener.
                    Overrides XERJ_URL. Default: the local node: http://localhost:9200,
                    or the port a local node recorded when :9200 is closed.
    --no-autostart  Do not start the local node when nothing answers at a
                    loopback URL. Env: XERJ_NO_AUTOSTART=1
    --hub-cache-dir <DIR>
                    Hub-first mode: with no node answering at the URL above,
                    xerj_hub_find, xerj_hub_def and xerj_hub_ask (def/files
                    with a corpus) fetch the signed hub catalogue and pack once
                    (at most 50 MB) into this bounded disk cache and answer
                    from it; a node that answers is used as before. Absolute
                    path. Off by default: hub tools never download.
                    Env: XERJ_HUB_CACHE_DIR (the hub: XERJ_HUB_URL)
    --tools <SET>   Which tools tools/list shows. default: the code-search
                    set (search, def, status, map, memory store/recall, field
                    report, hub ask/def/find when available). all: every tool,
                    full descriptions. Comma-separated names or short aliases
                    (e.g. def,search,refs) list only those tools. The server
                    rejects unavailable names. Unlisted tools remain callable.
                    Env: XERJ_MCP_TOOLS=all (or def,search,refs)
    --profile <minimal|core|full>
                    Strict tool-set tier. full: same as --tools all. core:
                    expose and enforce the 8 core coding, call-graph and memory
                    tools (xerj_search, xerj_def, xerj_references,
                    xerj_callers, xerj_callees, xerj_impact,
                    xerj_memory_recall, xerj_memory_store). minimal: expose and
                    enforce only xerj_search, xerj_def and xerj_references with
                    one-sentence descriptions and required-only schemas for
                    small or deferred-tool models.
    --auth <VALUE>  Authorization header sent verbatim on every proxied
                    request (e.g. 'ApiKey <token>'). Overrides XERJ_AUTH.
    --http          Serve MCP over Streamable HTTP (spec 2025-06-18) instead
                    of stdio: one endpoint, http://<bind>/mcp, JSON-RPC over
                    POST. For agents that only take a server URL. Serves the
                    read-only tools unless --allow-writes.
    --bind <ADDR:PORT>
                    Listen address for --http. Default: 127.0.0.1:9330. A
                    non-loopback address refuses to start without a token.
    --token-file <PATH>
                    Bearer token for --http, read from PATH (at least 16
                    characters; `openssl rand -hex 32`). Clients send
                    `Authorization: Bearer <token>`. Never the node's admin
                    key, never printed. Env: XERJ_MCP_TOKEN
    --allow-writes  With --http, also serve the tools that store, link,
                    delete or send (memory_store, brain_link/unlink, sources,
                    autoindex_remove, index_budget, field_report,
                    corpus_feedback, hub_ask, hub_def).
    --allow-origin <ORIGIN>
                    With --http, admit browser requests from ORIGIN
                    (scheme://host[:port]); repeatable. Requests with no
                    Origin and loopback origins are always admitted.
    --recipe-dir <DIR>
                    Register each *.toml recipe in DIR as a tool. The default
                    and full sets list every recipe. Named sets list only the
                    recipes you select. Minimal and core exclude recipes from
                    both tools/list and tools/call.
                    Each recipe runs over the corpora its [corpora] block names
                    (DIR/corpora/<corpus>.jsonl, or a signed
                    DIR/corpora/<corpus>-<pin8>.hubpack.tar.zst), with no call
                    to the node. An invalid recipe stops the server. Default:
                    none, so only the tools above are served. Env:
                    XERJ_RECIPE_DIR
    -h, --help      Show this help
    -V, --version   Print version and exit
    --disable-feedback
                    Turn feedback off: hide the invitation above, make
                    xerj_field_report and xerj_corpus_feedback send nothing
                    (they answer that feedback is off), and stop the automatic
                    hub corpus reviews after xerj_hub_ask / xerj_hub_def.
                    Without it they send in YOLO mode (yolo: true, while no
                    answer is stored) or with the user's OK (user_requested,
                    or a stored yes: xerj feedback --consent yes, or
                    consent: \"yes\" on the call); the automatic reviews only
                    on a stored yes.
                    Honoured in any position, including after --help.
                    Env: XERJ_DISABLE_FEEDBACK=true

ENVIRONMENT:
    XERJ_URL        Same as --url
    XERJ_AUTH       Same as --auth
    XERJ_NO_AUTOSTART=1  Same as --no-autostart
    XERJ_HUB_CACHE_DIR  Same as --hub-cache-dir
    XERJ_HUB_URL    The hub the hub tools fetch from. Default https://hub.xerj.org
    XERJ_MCP_TOOLS=all   Same as --tools (all, default, or comma-separated tools)
    XERJ_MCP_TOKEN  Bearer token for --http (--token-file wins)
    XERJ_RECIPE_DIR Same as --recipe-dir (--recipe-dir wins)

MCP CLIENT CONFIG (Claude Desktop, IDE agents, any mcpServers-shaped config):

    {
      \"mcpServers\": {
        \"xerj\": {
          \"command\": \"/home/you/.local/bin/xerj\",
          \"args\": [\"mcp\"],
          \"env\": { \"XERJ_URL\": \"http://localhost:9200\" }
        }
      }
    }

Use an ABSOLUTE path — `command -v xerj` prints it (PowerShell:
`(Get-Command xerj).Source`). The sh installer (https://xerj.org/get,
including Git Bash, MSYS and Cygwin) puts the binary in ~/.local/bin
(xerj.exe on Windows) and does not edit PATH. The PowerShell installer
(get.ps1) puts xerj.exe in %LOCALAPPDATA%\\Programs\\xerj and adds that
directory to the user PATH (opt out: XERJ_NO_PATH=1). An MCP host launched
from a desktop icon does not inherit your shell's PATH, so a bare \"xerj\"
fails there with no useful error. When the node is not running --insecure, add
\"XERJ_AUTH\": \"ApiKey <key>\" beside XERJ_URL; the key is <data-dir>/admin.key.
For a loopback node (localhost / 127.0.0.1 / [::1]) that step is optional:
with no XERJ_AUTH given, the server reads <data-dir>/admin.key itself (the
same locations `xerj autoindex` checks) and says which file on stderr.

REMOTE AGENTS (URL-only MCP clients, cloud agents):

    export XERJ_MCP_TOKEN=\"$(openssl rand -hex 32)\"
    xerj mcp --http                       # http://127.0.0.1:9330/mcp
    tailscale serve --bg 9330             # or: cloudflared tunnel --url
                                          # http://127.0.0.1:9330, ngrok http 9330

Give the agent https://<tunnel-host>/mcp and the header
`Authorization: Bearer <token>`. Set the token BEFORE starting a tunnel:
behind one, a loopback bind is reachable from the internet.
Guide: https://xerj.org/docs/agents/endpoints#remote-mcp

Diagnostics go to stderr; stdout carries only the JSON-RPC stream.
";

/// The help text with the feedback invitation spliced in above `USAGE:`, the
/// same position the other four surfaces use.
///
/// `xerj mcp` became a help surface after the invitation shipped, so by this
/// feature's own rule — every screen the top-level help advertises should ask —
/// it belongs here too.
pub fn help_text(feedback: bool) -> String {
    let (first, rest) = HELP_BODY
        .split_once("\nUSAGE:")
        .expect("HELP_BODY carries a USAGE: section");
    format!(
        "{first}\n{}USAGE:{rest}",
        xerj_common::feedback::block(feedback)
    )
    .replace("@@TOOLS@@", &tools_paragraph(hub_tools_served()))
}

/// Whether this process serves the `xerj_hub_*` tools. A build with no hub
/// signing key cannot verify a pack, so those tools are omitted from
/// `tools/list` and from this help — advertising them only produced a call
/// that exits with the no-key message.
fn hub_tools_served() -> bool {
    xerj_common::hub::hub_key_configured()
}

/// The tool sentence in `--help`. The count and the names are `tool_specs()`,
/// the same list `tools/list` returns, so this screen cannot say "thirteen"
/// while the root help says however many tools are actually served.
fn tools_paragraph(include_hub: bool) -> String {
    let specs = tool_specs_with(include_hub);
    let names: Vec<&str> = specs
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let list = names.join(", ");
    let listed = lean_specs(&specs);
    let default_names: Vec<&str> = listed
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let mut para = format!(
        "proxies {n} tools — {list} — to a\n\
         XERJ node that\n\
         is running. tools/list shows {d} of them by default ({default_list});\n\
         --tools all shows every one. When the URL is on this machine and nothing answers, it starts\n\
         the node that last served that port, detached (off: XERJ_NO_AUTOSTART=1).\n\
         To start one yourself:\n\
         `xerj --detach --insecure --data-dir ~/xerj-data`.\n",
        n = names.len(),
        d = default_names.len(),
        default_list = default_names.join(", "),
    );
    let hub: Vec<&str> = names
        .iter()
        .copied()
        .filter(|n| n.starts_with("xerj_hub_"))
        .collect();
    if !hub.is_empty() {
        para.push_str(&format!(
            "\nIt also serves {n} Corpus Hub tools — {list} — which run the `xerj ask` flow: \
             answered from packs already on\n\
             this machine (a tool call never downloads one; it names the `xerj hub pull`\n\
             line instead), from the catalogue already cached (never fetched; with none\n\
             cached they say to run `xerj hub sync`). Like `xerj ask`, they use the node above when it answers and\n\
             otherwise the automatic hub node. The one exception is opt-in: with\n\
             --hub-cache-dir set and no node answering, a definition or file-list\n\
             question is answered through a bounded, verified disk cache that fetches the\n\
             signed catalogue and pack once.\n",
            n = hub.len(),
            list = hub.join(", "),
        ));
    }
    para
}

/// Render `xerj tools list` from the same specifications that `tools/list`
/// serves. Keeping the formatter next to [`tool_specs`] makes the CLI and
/// protocol one source-of-truth instead of parallel inventories.
pub fn format_tools_list(specs: &Value, json: bool) -> Result<String, String> {
    let catalog = xerj_common::pack_catalog::build(specs)?;
    if json {
        serde_json::to_string_pretty(&catalog).map_err(|e| e.to_string())
    } else {
        Ok(xerj_common::pack_catalog::format_table(&catalog))
    }
}

pub fn run_tools_cli(args: &[String]) -> i32 {
    const HELP: &str = "\
xerj tools list — list the MCP tools grouped by pack

USAGE:
    xerj tools list [--json]

The table and JSON come directly from the same tool specifications served by
the MCP `tools/list` method. Empty packs stay visible so the catalog can
describe a release honestly before every planned pack has shipped.
";
    if args.is_empty() || matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        print!("{HELP}");
        return 0;
    }
    if args.first().map(String::as_str) != Some("list") {
        eprintln!("xerj tools: expected `list`\n\n{HELP}");
        return 2;
    }
    let mut json = false;
    for arg in &args[1..] {
        match arg.as_str() {
            "--json" => json = true,
            "-h" | "--help" => {
                print!("{HELP}");
                return 0;
            }
            other => {
                eprintln!("xerj tools list: unexpected argument '{other}'");
                return 2;
            }
        }
    }
    match format_tools_list(&tool_specs(), json) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(error) => {
            eprintln!("xerj tools list: {error}");
            1
        }
    }
}

/// Resolve the `Authorization` header value every proxied request will carry.
///
/// Precedence: `--auth` > `XERJ_AUTH` >, for a loopback base URL only, the
/// admin key a local node wrote for itself. The fallback exists because auth
/// is ON by default and `xerj init` deliberately writes no credential into
/// `.mcp.json` (project scope, meant to be committed) — without it, the
/// documented one-command setup 401s on every tool call (#961).
///
/// Returns the header value plus, when the value came from disk, the
/// [`xerj_common::localauth::DiscoveredKey`] it came from — the caller announces that path *and which
/// discovery step found it* on stderr, so the fallback is never silent and a
/// key that belongs to another project's node is visible as such (#2578).
/// Stdout stays JSON-RPC-only.
///
/// The loopback guard is the security boundary: discovery only ever runs for
/// a URL whose host is this machine, so a locally readable key can never be
/// sent off-box (including via the `http://localhost:9200@evil.com/` userinfo
/// trick — see `xerj_common::localauth`).
fn resolve_auth(
    auth_override: Option<String>,
    env_auth: Option<String>,
    base_url: &str,
) -> (
    Option<String>,
    Option<xerj_common::localauth::DiscoveredKey>,
) {
    // Empty strings count as unset: an empty XERJ_AUTH in a committed
    // .mcp.json must not shadow discovery and turn into `Authorization: `.
    if let Some(explicit) = auth_override
        .filter(|s| !s.is_empty())
        .or_else(|| env_auth.filter(|s| !s.is_empty()))
    {
        return (Some(explicit), None);
    }
    if !xerj_common::localauth::url_is_loopback(base_url) {
        return (None, None);
    }
    match xerj_common::localauth::discover_local_admin_key_for_url_with_origin(base_url) {
        // `XERJ_AUTH` is a complete header value ("ApiKey <token>"), so the
        // discovered bare key is formatted to the same documented shape.
        Some(found) => (Some(format!("ApiKey {}", found.key)), Some(found)),
        None => (None, None),
    }
}

/// Library entry point. `args` are the arguments *after* the subcommand
/// (`xerj mcp <args>`) or after the program name (`xerj-mcp <args>`).
///
/// Runs until stdin reaches EOF, which is how an MCP host shuts a stdio
/// server down.
pub async fn run(args: &[String]) -> anyhow::Result<()> {
    let mut url_override: Option<String> = None;
    let mut auth_override: Option<String> = None;
    let mut no_autostart = false;
    let mut http_mode = false;
    let mut bind: Option<String> = None;
    let mut token_file: Option<String> = None;
    let mut allow_writes = false;
    let mut allowed_origins: Vec<String> = Vec::new();
    let mut tools: Option<String> = None;
    let mut profile_arg: Option<String> = None;
    let mut recipe_dir: Option<String> = None;
    let mut hub_cache_dir: Option<String> = None;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{}", help_text(xerj_common::feedback::enabled()));
                return Ok(());
            }
            // Accepted, not acted on here: `feedback::enabled` reads the whole
            // argument list, so the flag works in any position. Without this
            // arm it would be rejected as an unknown argument on the one
            // surface it is meant to control.
            xerj_common::feedback::DISABLE_FLAG => {}
            "-V" | "--version" => {
                println!("xerj-mcp {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--hub-cache-dir" => {
                hub_cache_dir = Some(
                    it.next()
                        .ok_or_else(|| anyhow::anyhow!("--hub-cache-dir requires a directory"))?
                        .clone(),
                );
            }
            "--url" => {
                url_override = Some(
                    it.next()
                        .ok_or_else(|| anyhow::anyhow!("--url requires a value"))?
                        .clone(),
                );
            }
            "--auth" => {
                auth_override = Some(
                    it.next()
                        .ok_or_else(|| anyhow::anyhow!("--auth requires a value"))?
                        .clone(),
                );
            }
            "--no-autostart" => no_autostart = true,
            "--tools" => {
                tools = Some(
                    it.next()
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "--tools requires `default`, `all`, or comma-separated tool names"
                            )
                        })?
                        .clone(),
                );
            }
            "--profile" => {
                profile_arg = Some(
                    it.next()
                        .ok_or_else(|| {
                            anyhow::anyhow!("--profile requires `minimal`, `core` or `full`")
                        })?
                        .clone(),
                );
            }
            "--http" => http_mode = true,
            "--bind" => {
                bind = Some(
                    it.next()
                        .ok_or_else(|| anyhow::anyhow!("--bind requires ADDR:PORT"))?
                        .clone(),
                );
            }
            "--token-file" => {
                token_file = Some(
                    it.next()
                        .ok_or_else(|| anyhow::anyhow!("--token-file requires a path"))?
                        .clone(),
                );
            }
            "--allow-writes" => allow_writes = true,
            "--allow-origin" => allowed_origins.push(
                it.next()
                    .ok_or_else(|| anyhow::anyhow!("--allow-origin requires an origin"))?
                    .clone(),
            ),
            "--recipe-dir" => {
                recipe_dir = Some(
                    it.next()
                        .ok_or_else(|| anyhow::anyhow!("--recipe-dir requires a directory"))?
                        .clone(),
                );
            }
            other => {
                // Fail loudly: a typo'd flag that is silently ignored leaves the
                // agent talking to the wrong node with no way to notice.
                anyhow::bail!("unknown argument `{other}` — see `xerj mcp --help`");
            }
        }
    }

    // The HTTP-only flags mean nothing on stdio; accepting them silently would
    // leave an operator believing a write filter or a token was in force.
    if !http_mode {
        for (set, flag) in [
            (bind.is_some(), "--bind"),
            (token_file.is_some(), "--token-file"),
            (allow_writes, "--allow-writes"),
            (!allowed_origins.is_empty(), "--allow-origin"),
        ] {
            if set {
                anyhow::bail!("{flag} applies to the HTTP transport only: add --http");
            }
        }
    }
    // Which tools `tools/list` shows (and, for `--profile minimal` /
    // `--profile core`, enforces on `tools/call`). CLI flags win over the
    // environment; combining `--tools` and `--profile` on the same command
    // line is refused.
    if tools.is_some() && profile_arg.is_some() {
        anyhow::bail!("--tools and --profile cannot be combined; pass one or the other");
    }
    // Resolve named selections against the registered recipes before binding.
    let recipes = Arc::new(load_recipes(recipe_dir)?);
    let selection = if let Some(value) = profile_arg {
        match profile::parse_profile(&value, "--profile").map_err(|e| anyhow::anyhow!(e))? {
            profile::Profile::Minimal => profile::ToolSelection::MinimalProfile,
            profile::Profile::Core => profile::ToolSelection::CoreProfile,
            profile::Profile::Full => profile::ToolSelection::All,
        }
    } else {
        let parse = |value: &str, source| {
            profile::parse_tools(value, source, hub_tools_served(), &recipes)
                .map_err(anyhow::Error::msg)
        };
        match (tools, std::env::var(TOOLS_ENV).ok()) {
            (Some(value), _) => parse(&value, "--tools")?,
            (None, Some(value)) => parse(&value, TOOLS_ENV)?,
            (None, None) => profile::ToolSelection::Default,
        }
    };
    let http_setup = if http_mode {
        let addr: std::net::SocketAddr = bind
            .as_deref()
            .unwrap_or(http::DEFAULT_BIND)
            .parse()
            .map_err(|e| anyhow::anyhow!("--bind wants ADDR:PORT such as 127.0.0.1:9330: {e}"))?;
        let (token, token_source) = match token_file {
            Some(path) => {
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| anyhow::anyhow!("--token-file {path}: {e}"))?;
                // An empty file must not silently mean "no auth".
                if text.trim().is_empty() {
                    anyhow::bail!("--token-file {path} is empty: write the token into it");
                }
                (
                    Some(text.trim().to_string()),
                    format!("--token-file {path}"),
                )
            }
            None => (
                std::env::var(http::TOKEN_ENV)
                    .ok()
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty()),
                http::TOKEN_ENV.to_string(),
            ),
        };
        let token = token.filter(|t| !t.is_empty());
        // Before the socket is opened: a refused bind never listens at all.
        http::check_bind(&addr, token.as_deref())?;
        Some((
            addr,
            token_source,
            http::HttpOptions {
                token,
                allow_writes,
                allowed_origins,
            },
        ))
    } else {
        None
    };

    if let (Some((_, _, opts)), profile::ToolSelection::Selected(names)) = (&http_setup, &selection)
    {
        if let Some(name) = names.iter().find(|name| !opts.exposes(name, &recipes)) {
            anyhow::bail!("selected tool `{name}` is unavailable over read-only HTTP");
        }
    }
    // Hub-first mode (#2760): a setting that cannot work stops the server here.
    hub::configure(hub_cache_dir)?;
    profile::set_selection(selection);

    let base_url = url_override
        .or_else(|| std::env::var("XERJ_URL").ok())
        .filter(|s| !s.is_empty())
        // #3267: no URL given means the local node, on the port it recorded
        // (a node on :9280 is found), not a fixed :9200.
        .unwrap_or_else(xerj_common::localnode::default_url)
        .trim_end_matches('/')
        .to_string();
    let autostart = !no_autostart
        && !xerj_common::localnode::autostart_disabled()
        && xerj_common::localauth::url_is_loopback(&base_url);
    let _ = AUTOSTART.set(autostart);
    let (auth, auth_key_file) =
        resolve_auth(auth_override, std::env::var("XERJ_AUTH").ok(), &base_url);

    let client = node_http_builder(&base_url)
        .timeout(REQUEST_TIMEOUT)
        .build()?;

    let ctx = Ctx {
        client,
        base_url,
        auth,
    };

    if let Some((addr, token_source, opts)) = http_setup {
        announce_key_file(auth_key_file.as_ref());
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| anyhow::anyhow!("cannot listen on {addr}: {e}"))?;
        let local = listener.local_addr()?;
        let served = opts.tool_specs(&recipes).as_array().map_or(0, Vec::len);
        eprintln!(
            "xerj-mcp v{} — MCP Streamable HTTP server at http://{local}/mcp, proxying to {}",
            env!("CARGO_PKG_VERSION"),
            ctx.base_url,
        );
        eprintln!(
            "xerj-mcp: {served} tools served ({}); auth: {}",
            if opts.allow_writes {
                "every tool, --allow-writes"
            } else {
                "read-only; --allow-writes serves the rest"
            },
            if opts.token.is_some() {
                format!("bearer token required (from {token_source})")
            } else {
                format!(
                    "none, loopback only. Set {} before putting a tunnel in front of it",
                    http::TOKEN_ENV
                )
            }
        );
        return http::serve(ctx, recipes, listener, opts).await;
    }

    eprintln!(
        "xerj-mcp v{} — MCP stdio server, proxying to {}{}",
        env!("CARGO_PKG_VERSION"),
        ctx.base_url,
        if autostart {
            " (starts the local node if it is down; off: XERJ_NO_AUTOSTART=1)"
        } else {
            ""
        }
    );

    // Announced, never silent (same rule as `xerj autoindex`): MCP hosts
    // spawn this server with an arbitrary cwd, so which `admin.key` the
    // relative candidates resolved to is exactly the thing an onboarding
    // user needs to see when it works here and not there. The provenance and
    // the outside-the-working-tree warning are what make the "another
    // project's node answered" case visible instead of invisible (#2578).
    announce_key_file(auth_key_file.as_ref());

    // stdout is the JSON-RPC channel; stderr is for logs only.
    serve(
        ctx,
        recipes,
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}

/// The recipes `--recipe-dir` (else `XERJ_RECIPE_DIR`) names, announced on
/// stderr; the empty registry when neither is set.
fn load_recipes(flag: Option<String>) -> anyhow::Result<RecipeRegistry> {
    let Some(dir) = flag
        .or_else(|| std::env::var(RECIPE_DIR_ENV).ok())
        .filter(|dir| !dir.is_empty())
    else {
        return Ok(RecipeRegistry::new());
    };
    let registry = RecipeRegistry::load_dir(std::path::Path::new(&dir))?;
    if registry.is_empty() {
        eprintln!("xerj-mcp: warning: no *.toml recipe in {dir}; no recipe tool is served");
    } else {
        eprintln!(
            "xerj-mcp: loaded {} recipe tool(s) from {dir}: {}",
            registry.len(),
            registry.tool_names().join(", ")
        );
    }
    Ok(registry)
}

/// Say on stderr which `admin.key` the loopback fallback used, never silent.
fn announce_key_file(found: Option<&xerj_common::localauth::DiscoveredKey>) {
    if let Some(found) = found {
        eprintln!(
            "xerj-mcp: no --auth/XERJ_AUTH given; using the admin key at {} ({})",
            found.path.display(),
            found.provenance()
        );
        if let Some(warning) = found.foreign_warning("--auth or XERJ_AUTH") {
            eprintln!("xerj-mcp: warning: {warning}");
        }
    }
}

/// Serve `/mcp` over HTTP on an already bound listener, against the node at
/// `base_url` — for the end-to-end tests in `tests/`. Not a supported API.
#[doc(hidden)]
pub async fn serve_http_for_test(
    listener: tokio::net::TcpListener,
    base_url: &str,
    auth: Option<String>,
    opts: http::HttpOptions,
) -> anyhow::Result<()> {
    let base_url = base_url.trim_end_matches('/').to_string();
    let client = node_http_builder(&base_url)
        .timeout(REQUEST_TIMEOUT)
        .build()?;
    let ctx = Ctx {
        client,
        base_url,
        auth,
    };
    http::serve(ctx, Arc::new(RecipeRegistry::new()), listener, opts).await
}

/// [`serve_http_for_test`] with `recipes` served as tools, for the end-to-end
/// recipe tests in `tests/`. Not a supported API.
#[doc(hidden)]
pub async fn serve_http_with_recipes_for_test(
    listener: tokio::net::TcpListener,
    base_url: &str,
    auth: Option<String>,
    recipes: RecipeRegistry,
    opts: http::HttpOptions,
) -> anyhow::Result<()> {
    let base_url = base_url.trim_end_matches('/').to_string();
    let client = node_http_builder(&base_url)
        .timeout(REQUEST_TIMEOUT)
        .build()?;
    let ctx = Ctx {
        client,
        base_url,
        auth,
    };
    http::serve(ctx, Arc::new(recipes), listener, opts).await
}

/// The JSON-RPC loop over newline-delimited messages, apart from the process'
/// stdin/stdout so tests can drive it over an in-memory pipe.
///
/// Every `tools/call` runs on its own task, with or without an id, so a call
/// that waits on the node does not hold up the messages behind it (#2390,
/// #2898): `ping`,
/// `initialize`, `tools/list` and notifications stay inline because they never
/// wait on anything. Replies are matched by `id`, so they may go out in any
/// order. `notifications/cancelled` aborts the call it names, and no response
/// is written for it. Every reply goes through one writer task, so lines never
/// interleave. At end of input the loop waits for the calls still running and
/// writes their replies before returning, as the serial loop did.
async fn serve<R, W>(
    ctx: Ctx,
    recipes: Arc<RecipeRegistry>,
    reader: R,
    stdout: W,
) -> anyhow::Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let ctx = Arc::new(ctx);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut stdout = stdout;
        while let Some(msg) = rx.recv().await {
            write_msg(&mut stdout, &msg).await?;
        }
        anyhow::Ok(())
    });
    let in_flight = InFlight::default();
    let mut calls = tokio::task::JoinSet::new();
    let mut lines = reader.lines();

    while let Some(line) = lines.next_line().await? {
        // Reap finished calls so a long session does not accumulate them.
        while calls.try_join_next().is_some() {}
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let parsed: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                // Parse error: reply per JSON-RPC (id unknown → null).
                if tx
                    .send(rpc_error(Value::Null, -32700, format!("parse error: {e}")))
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        // JSON-RPC allows a batch (array) of messages. MCP 2024-11-05 uses it;
        // 2025-06-18 dropped it. Support both: object → single, array → batch.
        // A batch keeps the serial handling it always had, one reply per line.
        let responses: Vec<Value> = match parsed {
            Value::Array(batch) => {
                let mut out = Vec::new();
                for m in batch {
                    if let Some(r) = handle_message(&ctx, &recipes, m).await {
                        out.push(r);
                    }
                }
                out
            }
            msg if is_cancellation(&msg) => {
                if let Some(id) = msg.pointer("/params/requestId") {
                    in_flight.cancel(id);
                }
                Vec::new()
            }
            msg if is_tool_call(&msg) => {
                let key = msg.get("id").filter(|id| !id.is_null()).map(id_key);
                let (ctx, recipes, tx) = (ctx.clone(), recipes.clone(), tx.clone());
                match key {
                    Some(key) => {
                        let registry = in_flight.clone();
                        in_flight.start(&mut calls, key, move |token| async move {
                            let reply = handle_message(&ctx, &recipes, msg).await;
                            // A cancellation that got here first means: say nothing.
                            if registry.finish(token) {
                                if let Some(reply) = reply {
                                    let _ = tx.send(reply);
                                }
                            }
                        });
                    }
                    // No id (a notification: it runs, and is never answered)
                    // or a null id (answered with `id: null`). Both still run
                    // off the loop (#2898). No cancellation can name them, so
                    // they are not registered, and two of them cannot displace
                    // each other's reply.
                    None => {
                        calls.spawn(async move {
                            if let Some(reply) = handle_message(&ctx, &recipes, msg).await {
                                let _ = tx.send(reply);
                            }
                        });
                    }
                }
                Vec::new()
            }
            other => handle_message(&ctx, &recipes, other)
                .await
                .into_iter()
                .collect(),
        };

        if responses.into_iter().any(|resp| tx.send(resp).is_err()) {
            break; // the writer stopped: its error is returned below
        }
    }

    while calls.join_next().await.is_some() {}
    drop(tx);
    writer.await?
}

/// Any `tools/call`, whatever its id: each one waits on the node, so none may
/// run on the read loop (#2390, #2898).
fn is_tool_call(msg: &Value) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("tools/call")
}

fn is_cancellation(msg: &Value) -> bool {
    msg.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
}

/// A request id as a map key. JSON-RPC ids are strings or numbers and `2` is
/// not `"2"`, so the key is the id's JSON text.
fn id_key(id: &Value) -> String {
    id.to_string()
}

/// The `tools/call` requests still running, by request id, so a
/// `notifications/cancelled` can abort the right one.
#[derive(Clone, Default)]
struct InFlight(std::sync::Arc<std::sync::Mutex<InFlightCalls>>);

#[derive(Default)]
struct InFlightCalls {
    next: u64,
    by_id: std::collections::HashMap<String, (u64, tokio::task::AbortHandle)>,
}

/// Which call a task is, so a reused request id cannot finish or cancel
/// another call.
struct CallToken {
    key: String,
    seq: u64,
}

impl InFlight {
    /// Spawn `call` and register it. The lock is held across the spawn, so the
    /// call cannot finish (and look itself up) before it is registered.
    fn start<F, Fut>(&self, calls: &mut tokio::task::JoinSet<()>, key: String, call: F)
    where
        F: FnOnce(CallToken) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.next += 1;
        let seq = guard.next;
        let handle = calls.spawn(call(CallToken {
            key: key.clone(),
            seq,
        }));
        guard.by_id.insert(key, (seq, handle));
    }

    /// The call is done: `true` if it should reply, `false` if it was
    /// cancelled in the meantime.
    fn finish(&self, token: CallToken) -> bool {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match guard.by_id.get(&token.key) {
            Some((seq, _)) if *seq == token.seq => {
                guard.by_id.remove(&token.key);
                true
            }
            _ => false,
        }
    }

    /// Abort the running call with this id, if any. An unknown or finished id
    /// is ignored, as the MCP spec asks.
    fn cancel(&self, id: &Value) {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, handle)) = guard.by_id.remove(&id_key(id)) {
            handle.abort();
        }
    }
}

/// Serialize one JSON-RPC message and write it as a single newline-terminated
/// line (the MCP stdio framing), then flush.
async fn write_msg<W>(stdout: &mut W, msg: &Value) -> anyhow::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = serde_json::to_vec(msg)?;
    buf.push(b'\n');
    stdout.write_all(&buf).await?;
    stdout.flush().await?;
    Ok(())
}

/// Route one JSON-RPC message. Returns `Some(response)` for requests and
/// `None` for notifications (no `id` member) and messages that need no reply.
/// A notification is never answered, whatever its method (JSON-RPC 2.0 §4.1;
/// #2898); a `tools/call` notification still runs. An `id` of `null` is a
/// request and is answered with `id: null`.
async fn handle_message(ctx: &Ctx, recipes: &RecipeRegistry, msg: Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let is_notification = id.is_none();
    let method = msg.get("method").and_then(Value::as_str)?.to_string();

    let reply = match method.as_str() {
        "initialize" => rpc_result(id, initialize_result(&msg)),

        // Lifecycle / keepalive notifications — no response.
        "notifications/initialized" | "initialized" | "notifications/cancelled" => return None,

        "ping" => rpc_result(id, json!({})),

        "tools/list" => rpc_result(
            id,
            json!({ "tools": served_tool_specs_with_recipes(recipes) }),
        ),

        "tools/call" => rpc_result(id, call_tool_or_recipe(ctx, recipes, &msg).await),

        _ => rpc_error(
            id.unwrap_or(Value::Null),
            -32601,
            format!("method not found: {method}"),
        ),
    };
    (!is_notification).then_some(reply)
}

/// Check the profile before either dispatch path. Recipes run locally, before
/// any attempt to start or contact the node.
async fn call_tool_or_recipe(ctx: &Ctx, recipes: &RecipeRegistry, msg: &Value) -> Value {
    let name = msg
        .pointer("/params/name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(err) = profile::profile_rejection(&profile::selection(), name) {
        return tool_text(err, true);
    }
    if recipes.contains(name) {
        if let Some(result) = recipes.call(name, &recipes::call_arguments(msg)).await {
            return result;
        }
    }
    if !tool_needs_node(name) {
        return call_tool_inner(ctx, msg).await;
    }
    match ensure_node(&ctx.base_url).await {
        Ok(None) => call_tool_inner(ctx, msg).await,
        Ok(Some(started)) => with_start_note(call_tool_inner(ctx, msg).await, &started),
        Err(reason) => tool_text(node_start_failed(&ctx.base_url, &reason), true),
    }
}

/// Handle one JSON-RPC message exactly as the stdio loop does, against the node
/// at `base_url` — for the end-to-end tests in `tests/`, which cannot reach the
/// private dispatch. Not part of the supported API.
#[doc(hidden)]
pub async fn handle_message_for_test(
    base_url: &str,
    auth: Option<String>,
    msg: Value,
) -> Option<Value> {
    handle_message_with_recipes_for_test(base_url, auth, &RecipeRegistry::new(), msg).await
}

/// [`handle_message_for_test`] with `recipes` served as tools, for the
/// end-to-end recipe tests in `tests/`. Not part of the supported API.
#[doc(hidden)]
pub async fn handle_message_with_recipes_for_test(
    base_url: &str,
    auth: Option<String>,
    recipes: &RecipeRegistry,
    msg: Value,
) -> Option<Value> {
    let base_url = base_url.trim_end_matches('/').to_string();
    let client = node_http_builder(&base_url)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("build HTTP client");
    let ctx = Ctx {
        client,
        base_url,
        auth,
    };
    handle_message(&ctx, recipes, msg).await
}

/// Build the `initialize` result, echoing the client's requested protocol
/// version when present (our JSON-RPC handling is version-agnostic).
fn initialize_result(msg: &Value) -> Value {
    if let Some(info) = msg.get("params").and_then(|p| p.get("clientInfo")) {
        let field = |k: &str| {
            info.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        if let Ok(mut c) = CLIENT_INFO.lock() {
            *c = Some((field("name"), field("version")));
        }
    }
    let pv = msg
        .get("params")
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);

    json!({
        "protocolVersion": pv,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "xerj-mcp",
            "version": env!("CARGO_PKG_VERSION"),
        },
        // No field-report or corpus-rating request here (user decision,
        // 2026-12-09): a report is the user's yes/no, not an instruction to
        // every session.
        "instructions": profile::instructions_for(&profile::selection(), hub_tools_served()),
    })
}

// ─────────────────────────── JSON-RPC helpers ──────────────────────────────

fn rpc_result(id: Option<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "result": result })
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
}

/// A `tools/call` result carrying a single text block.
fn tool_text(text: impl Into<String>, is_error: bool) -> Value {
    json!({
        "content": [ { "type": "text", "text": text.into() } ],
        "isError": is_error,
    })
}

// ─────────────────────────────── Tools ─────────────────────────────────────

/// The two honesty sentences every `xerj_brain_*` tool description MUST carry
/// (SECOND_BRAIN_SPEC honesty rule; mirrors the crate's kNN precedent above).
const BRAIN_HONESTY: &str = " Honesty: links come from deterministic lexical \
     detection plus explicit assertions — not neural understanding. XERJ is a \
     search engine with a graph-shaped index over its own documents, not a \
     graph database.";

/// The rule an agent has to see before it reaches for `DELETE /ax-docs`.
const NEVER_DELETE_INDEX: &str = " Never DELETE an index you did not create in \
     this session. A shared default prefix is not a reason to delete one: use \
     `xerj autoindex remove --prefix <name>` (MCP tool `xerj_autoindex_remove` \
     is the same operation). It lists the indices, catalog rows, doc counts and \
     sizes, deletes nothing without confirmation, and never removes another \
     folder under that prefix.";

/// JSON-schema fragment for the optional `rerank` argument, shared by
/// `xerj_search` and `xerj_hybrid_search` so the two descriptions cannot drift.
///
/// The description is written for the reader that will act on it — an agent
/// deciding whether to spend a paid third-party call. It therefore says three
/// things a schema normally would not: when the stage is worth it, that it
/// needs a provider only the node's operator can configure, and that it is the
/// only search-time feature that sends document text off the node.
fn rerank_arg_schema(query_required: bool) -> Value {
    let defaults = xerj_rerank::RerankConfig::default();
    let question = if query_required {
        "`query` (string, REQUIRED for this tool): the natural-language question to \
         judge documents against."
    } else {
        "`query` (string): the natural-language question to judge documents against. \
         Filled in for you when the tool's `query` is a plain string (that mode also \
         returns the matching passage, which leads the text the judge reads); REQUIRED when \
         the tool's `query` is a `bool`, a `knn`, or anything else with no single \
         question in it (the node refuses rather than guess)."
    };
    let description = format!(
        "Optional second-stage reranking. XERJ sends the text of the top `window` hits \
         plus the question to an external relevance model, which returns a calibrated \
         probability (0..1) per document. Hits are reordered by it, that probability \
         REPLACES `_score`, and `min_score` prunes by it — an absolute relevance cut, \
         which a BM25 score cannot give you. \
         WORTH IT WHEN: a natural-language question over prose where the right document \
         is probably in the top {default_window} but not at the top; or you need a yes/no relevance \
         threshold rather than a relative rank. \
         NOT WORTH IT FOR: exact identifier or symbol lookups (the first stage already \
         ranks the definition first), filters, sorted or aggregation-only requests — it \
         adds a paid network round-trip per search. \
         NEEDS A CONFIGURED PROVIDER: the node's operator must have set a provider key \
         (`[rerank] api_key` or TYPESAFE_API_KEY). You cannot supply one in this call. \
         Without it the search fails with HTTP 503 `rerank_exception`; do not retry, \
         repeat the search without `rerank`. HTTP 403 means the operator disabled it. \
         PRIVACY: this is the only search-time feature that sends document text off the \
         node. Proxy embeddings (`[embedding] default_endpoint`) and the WAL tap also send \
         text off the node when an operator configures them, so never tell a user that \
         nothing else leaves the machine — do not use rerank on data that must stay local \
         unless the user has agreed. Only fields \
         the response returns are sent, so `_source` filtering also limits what leaves. \
         Pass true or {{}} for defaults, or an object with: {question} \
         `window` (int, default {default_window}, max {max_window}): how many top hits \
         are judged — every one is a paid judgement; `from`+`size` must fit inside it. \
         `min_score` (0..1): drop hits judged below this probability. \
         `fields` (string[]): which returned fields to send; default is every returned \
         string field. `instructions` (string): override what \"relevant\" means for \
         this corpus. `timeout_ms` (int, default {default_timeout_ms}). `model` (string). \
         `provider` (string, default \"jev\"): \"cohere\" uses Cohere Rerank when the \
         operator set `[rerank.cohere] api_key` or COHERE_API_KEY (models rerank-v5.0-fast, \
         rerank-v5.0-pro, rerank-v3.5; `instructions` and `min_score` are refused with it). \
         Cannot be combined with `sort`. \
         READ THE RESPONSE'S `_rerank` BLOCK: `applied: true` means the order is the \
         judge's and every `_score` is a probability or null (a hit with no verdict, \
         counted in `unjudged`, sorts last); `applied: false` means the provider missed \
         the deadline or answered nothing usable, and you are looking at the engine's own \
         order with engine scores, stated in `reason`.",
        default_window = defaults.window,
        max_window = xerj_rerank::MAX_WINDOW,
        default_timeout_ms = defaults.timeout.as_millis(),
    );
    json!({ "type": ["object", "boolean"], "description": description })
}

/// JSON-schema fragment for the optional `judge` argument (issue #1060),
/// shared by `xerj_search` and `xerj_hybrid_search` like [`rerank_arg_schema`].
///
/// Written for the agent deciding between the two second stages. The one
/// thing it must never do is blur them: `rerank` is a paid third-party call
/// that sends text off the node; `judge` is local, free, and sends nothing
/// anywhere — a different tool for a different budget, with a different
/// (lower, unproven) quality ceiling, and the description says both.
fn judge_arg_schema(query_required: bool) -> Value {
    let question = if query_required {
        "`query` (string, REQUIRED for this tool): the natural-language question to \
         judge documents against."
    } else {
        "`query` (string): the natural-language question to judge documents against. \
         Filled in for you when the tool's `query` is a plain string; REQUIRED when \
         the tool's `query` is a `bool`, a `knn`, or anything else with no single \
         question in it (the node refuses rather than guess)."
    };
    let description = format!(
        "Optional LOCAL judging of the returned hits — the zero-token second stage. \
         The node re-scores every hit it was about to return, in process, against the \
         question: no provider, no API key, no network call, and NO document text \
         leaves the machine (unlike `rerank`). Each judged hit carries `_p_relevant`, \
         a 0..1 relevance probability on an absolute scale — the engine's `_score` \
         stays untouched beside it — and hits are reordered by it. \
         `min_p` (0..1) drops hits judged below the probability and counts them in the \
         response's `judged` block (`{{kept, dropped}}`): an absolute relevance cut you \
         can threshold, which a BM25 score cannot give you. \
         USE IT WHEN: you want a per-hit relevance number or a keep/drop cut on every \
         search without cost, or the data must stay on the node. \
         HONEST CEILING: with no local model armed the judge is a deterministic lexical \
         scorer — it re-reads the same words the first stage read, with page-local \
         statistics, and has NO semantic signal. The response's `judged.scorer` says \
         which judge judged (`lexical` or `model`); read it before treating `_p_relevant` \
         as understanding. Prefer `rerank` (paid, egress) when semantic judgement is \
         worth the cost. \
         Pass true or {{}} for defaults, or an object with: {question} \
         `min_p` (0..1): drop hits judged below this probability. \
         Cannot be combined with `sort`. \
         READ THE RESPONSE'S `judged` BLOCK: `scorer` names the judge, `kept`/`dropped` \
         count the page, `unjudged` counts hits with no text to judge (they carry no \
         `_p_relevant` and sort last).",
    );
    json!({ "type": ["object", "boolean"], "description": description })
}

/// JSON-schema fragment for the optional `max_tokens` argument of the tools
/// that return raw JSON (`xerj_hybrid_search`, `xerj_semantic_search`,
/// `xerj_vector_search`, `xerj_memory_recall`), so the budget contract cannot
/// drift between them.
///
/// The description answers the three questions an agent deciding to spend a
/// budget has: what a token IS here (bytes / 4, honestly scoped as an
/// estimate), what happens when the budget binds (locators, not silent loss —
/// and an accounting block that says exactly what was cut), and the floor
/// below which the tool refuses rather than lie.
fn max_tokens_arg_schema() -> Value {
    max_tokens_schema_with(token_budget::DEFAULT_JSON_MAX_TOKENS, "")
}

/// [`max_tokens_arg_schema`] for a tool that answers with compact text unless
/// asked for JSON (`xerj_search`, `xerj_def`, `xerj_code_search`).
fn answer_max_tokens_arg_schema() -> Value {
    max_tokens_schema_with(
        token_budget::DEFAULT_MAX_TOKENS,
        &format!(
            " A text answer shrinks its passages to fit before it drops a file. With \
             format json the default is {}.",
            token_budget::DEFAULT_JSON_MAX_TOKENS
        ),
    )
}

fn max_tokens_schema_with(default: usize, text_answer: &str) -> Value {
    json!({
        "type": "integer",
        "minimum": token_budget::MIN_MAX_TOKENS,
        "default": default,
        "description": format!(
            "Token budget for the successful payload. A token is counted as {}: \
             every key, quote and bracket counts. \
             Errors are outside the budget and are never truncated.{text_answer} JSON \
             responses dedupe overlapping file:line passages first (higher-ranked wins); hits \
             that no longer fit are listed as LOCATORS ONLY (file:line, index/id) rather than \
             dropped, and the response's `_token_budget` block accounts for every hit: kept, \
             locator-only, deduped, dropped. Minimum {}; when omitted the budget is {}. Pass \
             a larger integer to request more.",
            token_budget::TOKENIZER_NAME,
            token_budget::MIN_MAX_TOKENS,
            default,
        )
    })
}

/// JSON-schema fragment for the `format` argument of the code tools.
fn format_arg_schema(json_note: &str) -> Value {
    json!({
        "type": "string",
        "enum": answer::FORMATS,
        "description": format!(
            "Shape of the answer. leant_passage (default for a plain query): `ok path:line : kind` \
             with `in <dir>/` prefix factoring and 1-space verbatim passage lines (0% BPE newline corruption). \
             leant: locator lines only. leane / leane_passage: legacy aliases for leant / leant_passage. \
             compact: legacy `─── path:line [kind]` passages. \
             meatl / meatl_passage: legacy `@ok f=path:line` lines. json: the raw response{json_note}. \
             LeanT grammar: https://leant.org/spec."
        )
    })
}

/// JSON-schema fragment for the `full` argument of the code tools.
fn full_arg_schema() -> Value {
    json!({
        "type": "integer",
        "minimum": 0,
        "maximum": answer::MAX_PASSAGE_CHARS,
        "description": format!(
            "Characters of each passage in a text answer (default {}; 0 = locators only). \
             Raise it instead of reading the file.",
            answer::DEFAULT_PASSAGE_CHARS
        )
    })
}

/// The tool specifications advertised via `tools/list`. The three `xerj_hub_*`
/// specs (`hub::specs`, appended last) are included only when this process
/// has a hub signing key; without one they cannot answer and are not listed.
/// Input schemas are plain JSON Schema; every property maps onto a field the
/// engine accepts.
///
/// Public because this is the single source of truth for the published
/// agent-facing schema at `landing/docs/agents/schemas/mcp-tools.json`, which
/// `tests/published_schema_drift.rs` pins to this function. The published file
/// once advertised six tools while the binary served ten — nobody noticed,
/// because nothing compared them.
pub fn tool_specs() -> Value {
    tool_specs_with(hub_tools_served())
}

/// Built-in tools listed in this process according to `--profile` or
/// `--tools` / `XERJ_MCP_TOOLS` (defaulting to [`lean_specs`]).
pub fn served_tool_specs() -> Value {
    served_tool_specs_with_recipes(&RecipeRegistry::new())
}

/// The page `xerj search` prints for a plain query: the `xerj_search` tool's
/// own answer, so the shell and MCP rank and print alike. `None` when the call
/// failed, matched nothing, or the target holds records rather than files.
pub fn search_page(q: &xerj_autoindex::search::RankedQuestion) -> Option<String> {
    let client = node_http_builder(q.url)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .ok()?;
    let ctx = Ctx {
        client,
        base_url: q.url.trim_end_matches('/').to_string(),
        auth: q.api_key.map(|k| format!("ApiKey {k}")),
    };
    let mut args = json!({"query": q.query, "index": q.pattern, "size": q.files});
    if let Some(full) = q.full {
        args["full"] = json!(full);
    }
    let msg = json!({"params": {"name": "xerj_search", "arguments": args}});
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let result = rt.block_on(call_tool_inner(&ctx, &msg));
    if result["isError"] == true {
        return None;
    }
    let text = result["content"][0]["text"].as_str()?;
    let found = text.starts_with("ok ") || text.contains("\nok ");
    found.then(|| text.to_string())
}

/// CLI entry point for `xerj callers`, `xerj callees`, and `xerj impact` (#1791).
/// Reuses `xerj-mcp`'s shared local-node HTTP client and auth discovery; never starts a node.
pub async fn run_callgraph_cli(kind: CallgraphCliKind, args: &[String]) -> i32 {
    if args.iter().any(|s| s == "--help" || s == "-h") {
        print!("{}", callgraph::cli_help(kind));
        return 0;
    }
    let opts = match callgraph::parse_cli_options(kind, args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let label = match kind {
        CallgraphCliKind::Callers => "xerj callers",
        CallgraphCliKind::Callees => "xerj callees",
        CallgraphCliKind::Impact => "xerj impact",
    };
    let base_url = opts
        .url
        .or_else(|| std::env::var("XERJ_URL").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(xerj_common::localnode::default_url)
        .trim_end_matches('/')
        .to_string();
    xerj_common::localnode::ensure_for_cli(label, &base_url);
    let (auth, found) = resolve_auth(opts.auth, std::env::var("XERJ_AUTH").ok(), &base_url);
    if let Some(found) = found {
        eprintln!(
            "{label}: using local admin key at {} ({})",
            found.path.display(),
            found.provenance()
        );
        if let Some(warning) = found.foreign_warning("--auth or XERJ_AUTH") {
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
    let result = match kind {
        CallgraphCliKind::Callers => callgraph::run_callers(&ctx, &opts.args).await,
        CallgraphCliKind::Callees => callgraph::run_callees(&ctx, &opts.args).await,
        CallgraphCliKind::Impact => callgraph::run_impact(&ctx, &opts.args).await,
    };
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    if result["isError"] == true {
        eprintln!("error: {text}");
        1
    } else {
        println!("{text}");
        0
    }
}

/// [`tool_specs`] with the hub tools forced in or out. Tests use this so they
/// do not have to mutate `XERJ_HUB_PUBKEY`, which is process-global.
pub fn tool_specs_with(include_hub: bool) -> Value {
    let mut list = vec![
        def::spec(),
        references::spec(),
        callgraph::callers_spec(),
        callgraph::callees_spec(),
        callgraph::impact_spec(),
        batch::spec(),
    ];
    let rest = json!([
        {
            "name": "xerj_search",
            "description":
                "Use instead of grep when you know what the code does but not the exact \
                 string or file: plain words in, the 5 best files out as `path:line [kind]` \
                 with the matching lines, each file once. For an exact string or a regex, \
                 grep is fine. Ranking is BM25 (the words you type, not their meaning) \
                 unless the indexes searched embed with a trained model (neural or proxy): \
                 then a sentence-shaped query also runs a semantic kNN leg fused with BM25 by RRF, \
                 and the answer's count line says `ranked by bm25 + semantic`. Files a \
                 literal search of the query's words finds on disk join the page (tagged \
                 `[on disk]` when the index did not rank them). \
                 Pass `prefix` (a `xerj search --prefix` value, \
                 resolved by that command) or `index` (a name or pattern) — not both; \
                 with neither, searches `ax-*`. Pass `query` as a PLAIN STRING for the \
                 definition-first code search (ranks the file that defines a symbol \
                 above files that merely mention it — the right default for code): the \
                 answer is compact text, and a stale index adds one `stale index` line \
                 with the reindex command. `format: \"json\"` returns the engine's response \
                 instead (POST /{index}/_search); the rest of this description is about that \
                 JSON. Pass `query_dsl` (an ES query-DSL object, e.g. {\"term\":{\"status\":\"open\"}}, \
                 or a bool clause) for structured queries: those answer in JSON. Omit both \
                 for match_all. \
                 Optional `rerank` adds a second stage that re-judges the top hits with \
                 an external relevance model — read that argument's description before \
                 using it: it needs a provider the operator configured, and it sends \
                 document text off the machine. Optional `judge` re-judges the returned \
                 hits LOCALLY (zero tokens, nothing leaves the node) and adds a \
                 `_p_relevant` probability per hit — see that argument's description \
                 for its honest ceiling. \
                 Each hit carries `match_line` when a query term sits in the passage: \
                 the absolute 1-based source line of the best-scoring match (a tie \
                 takes the earliest line), and `match_lines` for every matched line \
                 (capped). Cite `path:match_line`. Both are omitted when no term is \
                 located or the passage start line is unknown. `start_line` remains \
                 the passage start. \
                 Pass `max_tokens` to override the default budget (see that argument \
                 for how a token is counted, exceptions and the locator-only rule). \
                 If this prefix was autoindexed from a folder on this machine and a file \
                 there is newer than the last run, or an indexed file has been removed, \
                 the response adds `_xerj.hints` code `index_stale` with the last index \
                 time and a reindex command. Hits are returned with that hint. The check \
                 stats at most 4096 entries, stops after 100ms, and skips hidden and \
                 ignored paths. \
                 The response's `_xerj.embed_mode` names the embedder the searched \
                 indexes run (an index keeps the one it was built with: `neural` for a new \
                 index on an rc.106 node that loaded its model, else `lexical` feature \
                 hashing); a natural-language query on lexical indexes adds `_xerj.hints` \
                 code `lexical_embedder` (words match, not meaning).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "index": {
                        "type": "string",
                        "description": format!(
                            "Index name or pattern to search. Defaults to `ax-*` — \
                             the prefix `xerj autoindex` writes — so the common case needs \
                             no argument. Pass an explicit name to search anything else. \
                             Cannot be combined with `prefix`.{NEVER_DELETE_INDEX}"
                        )
                    },
                    "prefix": {
                        "type": "string",
                        "description": "Autoindex prefix, resolved by the same function as \
                         `xerj search --prefix` and `xerj autoindex --prefix`: lower-case \
                         [a-z0-9] runs joined by '-', so `project` searches `project-*` and \
                         `My_Proj` searches `my-proj-*`. A trailing `-*` is dropped. \
                         Whitespace is trimmed. An empty prefix, a prefix with no [a-z0-9] \
                         character, or a prefix that cannot name an index is an error before \
                         any request. Cannot be combined with a non-empty `index`. With \
                         neither argument, searches `ax-*` (the CLI default when `--prefix` \
                         is omitted)."
                    },
                    "query": {
                        "type": "string",
                        "description": "What to search for, in plain words — the definition-first code search \
                         `xerj search` runs. Use `query_dsl` for a structured clause. Omit both for \
                         legacy match_all browsing; explicit query_dsl: {match_all: {}} is clearer. \
                         A string that is a JSON object (\"{\\\"match_all\\\":{}}\") is read as \
                         query DSL, and `_xerj.hints` says so."
                    },
                    "query_dsl": {
                        "type": "object",
                        "description": "An Elasticsearch query-DSL clause, used INSTEAD of `query` when the \
                         search needs structure plain words cannot express — a `filter`, a `bool`, a `knn`, \
                         a field-scoped `match`, an explicit `match_all`. Cannot be combined with `query`. \
                         The engine's own order is kept."
                    },
                    "size": { "type": "integer", "description": "Max files in a text answer (default 5), max hits in a JSON response (default engine value)." },
                    "full": full_arg_schema(),
                    "format": format_arg_schema(" (default for `query_dsl` and for match_all)"),
                    "from": { "type": "integer", "description": "Offset for pagination." },
                    "sort": { "description": "ES sort clause (array or object)." },
                    "_source": { "description": "Source filtering (bool, field, or {includes,excludes})." },
                    "include_vectors": vectors::arg_schema(),
                    "mode": hybrid::mode_schema(),
                    "rerank": rerank_arg_schema(false),
                    "judge": judge_arg_schema(false),
                    "max_tokens": answer_max_tokens_arg_schema()
                }
            }
        },
        {
            "name": "xerj_semantic_search",
            "description":
                "Meaning-based search over a `semantic_text` field. The query text is \
                 embedded SERVER-SIDE by the index's own embedder (no external API key; \
                 see `_xerj.embed_mode` below), then matched by vector similarity. Proxies POST /{index}/_search \
                 with {\"query\":{\"semantic\":{...}}}. \
                 The response's `_xerj.embed_mode` names the embedder the searched \
                 indexes run (an index keeps the one it was built with: `neural` for a new \
                 index on an rc.106 node that loaded its model, else `lexical` feature \
                 hashing); a natural-language query on lexical indexes adds `_xerj.hints` \
                 code `lexical_embedder` (words match, not meaning). \
                 Pass `max_tokens` to override the default budget (see that argument \
                 for how a token is counted, exceptions and the locator-only rule).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "index": { "type": "string" },
                    "field": { "type": "string", "description": "Name of the semantic_text field." },
                    "query": { "type": "string", "description": "Natural-language query text to embed and match." },
                    "k": { "type": "integer", "description": "Number of nearest results (default 10)." },
                    "filter": { "type": "object", "description": "Optional ES query clause applied as a pre-filter." },
                    "_source": { "description": "Source filtering (bool, field, or {includes,excludes})." },
                    "include_vectors": vectors::arg_schema(),
                    "max_tokens": max_tokens_arg_schema()
                },
                "required": ["index", "field", "query"]
            }
        },
        {
            "name": "xerj_vector_search",
            "description":
                "K-nearest-neighbour search over a `dense_vector` field, given a \
                 caller-supplied query vector. NOTE: unfiltered kNN is HNSW-served \
                 (approximate) with exact rescoring — measured recall@10 1.00 on the \
                 official bench query; num_candidates sets the beam width (floored at \
                 800). Filtered kNN, non-cosine metrics, SQ8 fields, and small indexes \
                 run an exact brute-force scan. \
                 Proxies POST /{index}/_search with a top-level {\"knn\":{...}}. \
                 Pass `max_tokens` to override the default budget (see that argument \
                 for how a token is counted, exceptions and the locator-only rule).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "index": { "type": "string" },
                    "field": { "type": "string", "description": "Name of the dense_vector field." },
                    "query_vector": {
                        "type": "array",
                        "items": { "type": "number" },
                        "description": "Query embedding; length must match the field's dims."
                    },
                    "k": { "type": "integer", "description": "Number of nearest neighbours (default 10)." },
                    "num_candidates": { "type": "integer", "description": "Optional candidate pool size." },
                    "filter": { "type": "object", "description": "Optional ES query clause applied as a pre-filter." },
                    "_source": { "description": "Source filtering (bool, field, or {includes,excludes})." },
                    "include_vectors": vectors::arg_schema(),
                    "max_tokens": max_tokens_arg_schema()
                },
                "required": ["index", "field", "query_vector"]
            }
        },
        {
            "name": "xerj_hybrid_search",
            "description":
                "Hybrid search: fuse several sub-queries (e.g. a lexical `match` plus a \
                 vector `knn`) into one ranked list. Fusion is `rrf` (reciprocal-rank) or \
                 `linear` (weighted). Proxies POST /{index}/_search with \
                 {\"query\":{\"hybrid\":{\"queries\":[...],\"fusion\":...}}}. \
                 Optional `rerank` re-judges the fused top hits with an external \
                 relevance model; here `rerank.query` is REQUIRED, because a hybrid \
                 search has several sub-queries and no single question to read. \
                 Optional `judge` re-judges the fused hits LOCALLY (zero tokens, \
                 nothing leaves the node); `judge.query` is REQUIRED for the same \
                 reason. \
                 The response's `_xerj.embed_mode` names the embedder the searched \
                 indexes run (an index keeps the one it was built with: `neural` for a new \
                 index on an rc.106 node that loaded its model, else `lexical` feature \
                 hashing); a natural-language query on lexical indexes adds `_xerj.hints` \
                 code `lexical_embedder` (words match, not meaning). \
                 Pass `max_tokens` to override the default budget (see that argument \
                 for how a token is counted, exceptions and the locator-only rule).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "index": { "type": "string" },
                    "queries": {
                        "type": "array",
                        "description":
                            "Sub-queries to fuse. Each item is {\"query\": <ES query clause>, \
                             \"weight\": <number, optional>}.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "query": { "type": "object" },
                                "weight": { "type": "number" }
                            },
                            "required": ["query"]
                        }
                    },
                    "fusion": {
                        "type": "string",
                        "enum": ["rrf", "linear"],
                        "description": "Fusion strategy (default rrf)."
                    },
                    "size": { "type": "integer", "description": "Max fused hits to return." },
                    "_source": { "description": "Source filtering (bool, field, or {includes,excludes})." },
                    "include_vectors": vectors::arg_schema(),
                    "rerank": rerank_arg_schema(true),
                    "judge": judge_arg_schema(true),
                    "max_tokens": max_tokens_arg_schema()
                },
                "required": ["index", "queries"]
            }
        },
        {
            "name": "xerj_memory_store",
            "description":
                "Store a durable agent memory in a namespace. The text is BM25-indexed \
                 and (via a semantic_text field) embedded by the memory index's own \
                 embedder, so `semantic:true` recall can find it: by meaning when that \
                 index embeds with the neural model, by word features when it is lexical. \
                 Proxies POST /_memory/{namespace}. Set `dedup:true` to skip writing a \
                 near-identical existing memory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string", "description": "Memory namespace (isolates recall)." },
                    "text": { "type": "string", "description": "Free text of the memory." },
                    "metadata": { "type": "object", "description": "Optional structured metadata." },
                    "id": { "type": "string", "description": "Optional explicit id (upsert)." },
                    "vector": {
                        "type": "array",
                        "items": { "type": "number" },
                        "description": "Optional precomputed embedding to enable vector recall."
                    },
                    "dedup": { "type": "boolean", "description": "Skip write if a near-duplicate exists." },
                    "dedup_threshold": { "type": "number", "description": "Similarity threshold for dedup." }
                },
                "required": ["namespace", "text"]
            }
        },
        {
            "name": "xerj_memory_recall",
            "description":
                "Recall the most relevant memories from a namespace. Default is BM25 text \
                 recall; set `semantic:true` to embed the query server-side with the memory \
                 index's own embedder (by meaning when it is neural, by word features when \
                 it is lexical); set `hybrid:true` to run both over the same `query` and fuse them \
                 by reciprocal rank; supply `vector` for pure vector recall. Proxies \
                 POST /_memory/{namespace}/_recall. \
                 Pass `max_tokens` to cap the response at a token budget (never exceeded; \
                 see that argument for how a token is counted and the locator-only rule).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string" },
                    "query": { "type": "string", "description": "Query text (BM25, or embedded when semantic:true)." },
                    "semantic": { "type": "boolean", "description": "Embed `query` server-side with the memory index's own embedder and recall by vector similarity (meaning only when that index embeds with the neural model)." },
                    "hybrid": {
                        "type": "boolean",
                        "description":
                            "Run BM25 and server-side semantic recall over `query` and fuse the \
                             two rankings (reciprocal rank fusion). Off by default; cannot be \
                             combined with `vector` or `semantic`."
                    },
                    "fusion": {
                        "type": "string",
                        "enum": ["rrf", "linear"],
                        "description": "Fusion for hybrid:true — `rrf` (default) or `linear`."
                    },
                    "vector": {
                        "type": "array",
                        "items": { "type": "number" },
                        "description": "Query embedding for pure vector recall (takes precedence)."
                    },
                    "k": { "type": "integer", "description": "Number of memories to return (default 10)." },
                    "filter": { "type": "object", "description": "Optional metadata pre-filter (ES query clause)." },
                    "recency_weight": {
                        "type": "number",
                        "description": "Blend relevance with recency in [0,1]; 0=pure relevance, 1=pure recency."
                    },
                    "graph": {
                        "type": "object",
                        "description":
                            "Optional graph coupling with the namespace's second-brain links \
                             (edges index `.xerj-memory-{ns}-edges`). `restrict` recalls only \
                             within graph reach of the seeds; `blend` lets graph proximity pull \
                             related memories up. Degrades gracefully (`no_edges_index:true` in \
                             the response) when the namespace has no links yet.",
                        "properties": {
                            "mode": { "type": "string", "enum": ["restrict", "blend"] },
                            "seeds": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Seed node ids. Required for restrict; blend defaults to the top-5 base-recall hits."
                            },
                            "hops": { "type": "integer", "description": "1 (default) or 2." },
                            "types": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Link-type allowlist."
                            },
                            "weight": { "type": "number", "description": "Blend weight in [0,1], default 0.3. Ignored for restrict." },
                            "as_of": { "description": "Bi-temporal cut: epoch-ms number or RFC3339 string (default now)." }
                        },
                        "required": ["mode"]
                    },
                    "max_tokens": max_tokens_arg_schema()
                },
                "required": ["namespace"]
            }
        },
        {
            "name": "xerj_brain_ego",
            "description": format!(
                "One node's annotated neighborhood in a second brain: every link with \
                 direction, hop, type, confidence, and the evidence that justified it, \
                 plus node previews and a `not_shown` accounting of anything clipped. \
                 Links are believed-since/retired (`valid_at`/`invalid_at`); pass `as_of` \
                 to replay a past moment. Hops cap at 2 by design — iterate from \
                 `reachable`. Proxies GET /_graph/{{brain}}/ego.{BRAIN_HONESTY}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "brain": { "type": "string", "description": "Brain name (as created by `xerj brain <folder>` or the link tool)." },
                    "node": { "type": "string", "description": "Node id to expand from (a document _id in the brain's nodes index)." },
                    "hops": { "type": "integer", "enum": [1, 2], "description": "Neighborhood radius: 1 (default) or 2. Capped at 2 by design." },
                    "direction": { "type": "string", "enum": ["out", "in", "both"], "description": "Which links to follow (default both)." },
                    "types": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Link-type allowlist (e.g. [\"references\"]); absent = all types."
                    },
                    "limit": { "type": "integer", "description": "Max returned links; engine clamps to 1..=1000 (default 100). Clipped remainder is reported in `not_shown`." },
                    "as_of": { "description": "Bi-temporal cut: epoch-ms number or RFC3339 string. Replays what the brain believed at that moment (default now)." },
                    "include_expired": { "type": "boolean", "description": "Also return retired links; their `invalid_at` says when they stopped being believed (default false)." },
                    "include_nodes": { "type": "boolean", "description": "Hydrate node title/preview summaries (default true here — the proxy sets it explicitly)." }
                },
                "required": ["brain", "node"]
            }
        },
        {
            "name": "xerj_brain_link",
            "description": format!(
                "Assert a link between two nodes in a second brain, with the evidence \
                 that justifies it — pass the exact quote you are relying on. \
                 edge_id is deterministic over (src, type, dst, valid_at), so \
                 re-asserting the same fact is idempotent (`created:true/false`); \
                 `valid_at` defaults to server-now, so pass it explicitly when a \
                 retry must dedupe. Proxies POST \
                 /_graph/{{brain}}/link.{BRAIN_HONESTY}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "brain": { "type": "string", "description": "Brain name. The edges index is created lazily on first link." },
                    "src": { "type": "string", "description": "Source node id (a document _id)." },
                    "dst": { "type": "string", "description": "Destination node id. Must differ from `src` (no self-links)." },
                    "type": { "type": "string", "description": "Link type, e.g. references, mentions, contradicts." },
                    "evidence": {
                        "type": "object",
                        "description": "Why this link exists: {quote, source, offset} — the exact text relied on, where it came from, and its byte offset. Optional, but a link without evidence is shown as asserted-not-detected.",
                        "properties": {
                            "quote": { "type": "string" },
                            "source": { "type": "string" },
                            "offset": { "type": "integer" }
                        }
                    },
                    "weight": { "type": "number", "description": "Link strength in [0,1], default 1.0." },
                    "confidence": { "type": "number", "description": "Assertion confidence in [0,1], default 1.0." },
                    "valid_at": { "description": "When the fact became true: epoch-ms number or RFC3339 string (default now). Part of the deterministic edge_id." }
                },
                "required": ["brain", "src", "dst", "type"]
            }
        },
        {
            "name": "xerj_brain_unlink",
            "description": format!(
                "Retire a link in a second brain — never delete: the edge is \
                 soft-invalidated and stays queryable at past `as_of` moments. Get \
                 `edge_id` from ego responses. Idempotent: retiring an already-retired \
                 link reports `already_invalid_at`. Proxies \
                 DELETE /_graph/{{brain}}/link/{{edge_id}}.{BRAIN_HONESTY}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "brain": { "type": "string", "description": "Brain name." },
                    "edge_id": { "type": "string", "description": "The link's id, from an ego response." },
                    "invalid_at": { "description": "When the fact stopped being true: epoch-ms number or RFC3339 string (default: server now). The server separately records when it learned this (`expired_at`)." }
                },
                "required": ["brain", "edge_id"]
            }
        },
        {
            "name": "xerj_brain_overview",
            "description": format!(
                "Orientation call for a second brain: does it exist, live vs retired \
                 link counts, hub nodes (most linked), what taught it (per-detector \
                 counts), link types, and a created-over-time timeline. Cheap bounded \
                 aggregations, always current; pass `as_of` to summarize a past moment. \
                 Proxies GET /_graph/{{brain}}/overview.{BRAIN_HONESTY}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "brain": { "type": "string", "description": "Brain name." },
                    "as_of": { "description": "Bi-temporal cut: epoch-ms number or RFC3339 string (default now)." },
                    "top": { "type": "integer", "description": "Size of every top-N list; engine clamps to 1..=50 (default 10)." }
                },
                "required": ["brain"]
            }
        },
        {
            "name": "xerj_map",
            "description": format!(
                "{} {}{NEVER_DELETE_INDEX}",
                concat!(
                "Per-index FIELD MAP from this node's autoindex catalog — call it ",
                "BEFORE writing query DSL, so you stop guessing field names. For each ",
                "catalogued index: record count, time field and time range, semantic ",
                "body field, and every field the profiler inferred — name, es_type ",
                "(keyword|text|long|double|boolean|date|semantic_text), date encoding, ",
                "semantic tag, cardinality estimate, coverage, up to 5 examples, and ",
                "the sampled date AND numeric min-max (numeric ranges appear on `long` ",
                "fields only; fractional `double` ranges are not tracked). Reads the ",
                "catalog index `autoindex-catalog` that `xerj autoindex <folder>` ",
                "writes; never-autoindexed indexes are not listed. Honesty: every fact ",
                "is inferred from a bounded sample taken at autoindex time — ",
                "cardinality is an estimate (with `cardinality_overflow:true` it means ",
                "AT LEAST that many), and min/max/coverage describe the sample, not ",
                "the whole index. Up to 100 indexes per call (`indexes_omitted` ",
                "reports more). When more than 8 indexes match and you did not pass ",
                "`index`, the answer is a SUMMARY page (index, records, field names) ",
                "— pass `index` or `detail: true` with `offset`/`limit` for full fields. ",
                "`index_runs` lists, per autoindex prefix, `indexed_at`, `root` and, for a ",
                "local git checkout, `indexed_commit` (HEAD at index time, from the reflog) ",
                "and `head_commit` (HEAD now): compare them before trusting line numbers."
            ), xerj_autoindex::catalog::MAP_NAMESPACE_HINT),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "index": {
                        "type": "string",
                        "description": "Index name or `*`-glob (e.g. `ax-logs`, `ax-*`). Default: every \
                         catalogued index. An exact name filters engine-side; a glob filters \
                         against the catalog before the 100-index limit."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Skip this many datasets (largest record count first) before rendering. Default 0."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": map::MAX_INDEXES,
                        "description": format!(
                            "How many datasets to return (1..={}). Default: {} on a summary page, otherwise every dataset this call fetched (up to {}).",
                            map::MAX_INDEXES, map::SUMMARY_PAGE, map::MAX_INDEXES
                        )
                    },
                    "detail": {
                        "type": "boolean",
                        "description": "true = full field entries. false = summary rows (index, records, field names). Default: summary when more than 8 indexes match and `index` was not passed; full entries otherwise."
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": map::MIN_MAX_BYTES,
                        "description": format!(
                            "Per-index byte budget for one rendered index entry (default {}). \
                             An entry NEVER exceeds it: the trim ladder first cuts per-field \
                             examples to one, then drops examples, then per-field notes, then \
                             the lowest-coverage fields — and the entry's `trimmed` and \
                             `fields_omitted` say exactly what went. The budget is per index; \
                             a multi-index response carries one such entry per index. Minimum {}.",
                            map::DEFAULT_MAX_BYTES,
                            map::MIN_MAX_BYTES,
                        )
                    }
                }
            }
        },
        {
            "name": "xerj_index_budget",
            "description": format!(
                "{}{NEVER_DELETE_INDEX}",
                concat!(
                "Count a folder and estimate the index BEFORE xerj autoindex hashes or ",
                "embeds anything. Returns file and byte counts by kind (code, prose, pdf, ",
                "data, binary, other — by extension, before content sniff) and by top-level ",
                "folder, the free-space budget from the node's flood-stage watermark ",
                "(the same GET /_cat/allocation row autoindex uses; a node that omits ",
                "disk.flood_stage is not guessed at), and one or more plans with what ",
                "each drops. This tool does not index. When decision_required is true, ",
                "show the plans to the user and re-run `xerj autoindex` with --plan <name> ",
                "or --yes for the recommended plan that fits. Do not start a run that ",
                "does not fit. The ratios were measured with lexical feature-hash ",
                "vectors; the built-in neural model (rc.106's default for a new index ",
                "when the node can load it) writes vectors of the same width but embeds ",
                "far slower. Kinds without a measured calibration are ",
                "unmeasured and do not refuse the run."
            )),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Folder to count. Nothing inside it is hashed."
                    },
                    "prefix": {
                        "type": "string",
                        "description": "Index prefix to check for an existing copy of this folder (default ax)."
                    },
                    "max_index_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional cap on the estimated index, in bytes. The disk budget is the free space under the flood-stage watermark; this lowers it."
                    },
                    "no_semantic": {
                        "type": "boolean",
                        "description": "Price the plans without semantic_text vectors, as --no-semantic would."
                    }
                },
                "required": ["path"]
            }
        },
        {
            "name": "xerj_autoindex_remove",
            "description": format!(
                "{}{NEVER_DELETE_INDEX}",
                concat!(
                "Delete one autoindexed folder. Reads the autoindex catalog and returns ",
                "exactly the indices, catalog rows, doc counts and sizes that belong to ",
                "`prefix` (and to `root`, when the prefix holds more than one folder). ",
                "Pass `confirm: true` only after you have read that plan. Without it ",
                "nothing is deleted and the result is an error, so a caller cannot ",
                "mistake the preview for a completed delete. An index another folder ",
                "under the same prefix still names is left in place. `autoindex-catalog` ",
                "is never deleted. This does not walk or index a folder."
            )),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prefix": {
                        "type": "string",
                        "description": "The prefix the folder was indexed with. Required. The shared default `ax` is not assumed."
                    },
                    "root": {
                        "type": "string",
                        "description": "The folder to drop, when `prefix` holds more than one. Omit it only when the plan lists a single root."
                    },
                    "confirm": {
                        "type": "boolean",
                        "description": "Delete what the plan lists. false, or omitted, prints the plan and deletes nothing."
                    },
                    "uncataloged": {
                        "type": "boolean",
                        "description": "Only when the plan says the prefix has no catalog run and no resume journal and lists `uncataloged` indices (a build that never reached finalize): include those live `<prefix>-*` indices in the plan. They are deleted only with `confirm: true`."
                    }
                },
                "required": ["prefix"]
            }
        },
        {
            "name": "xerj_status",
            "description": concat!(
                "Is this node up, and what is on it? Answers the \"is it running\" ",
                "question in one call, without a search and without reading the ",
                "autoindex catalog: up to three GETs with bounded response bodies. Reports the ",
                "Elasticsearch-compatible version the node claims, cluster health, ",
                "visible index count and up to 20 names, and whether `autoindex-catalog` ",
                "appears in that list. A missing catalog does not mean other indices are empty. ",
                "Call this before concluding that a 404 from xerj_map or ",
                "xerj_search means the node is down. Failed, refused, malformed or oversized ",
                "probes remain errors with unknown fields, rather than successful empty results."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "xerj_sources",
            "description": concat!(
                "Live database sources on this node: connect once and the index stays current. ",
                "action=list shows every source with its state; action=status shows one ",
                "(snapshotting with percent and ETA, streaming, lagging, polling, or error with ",
                "a message and a fix hint; replication lag in seconds, rows/s, last confirmed ",
                "LSN); action=connect registers a Postgres database (postgres://user@host:port/db, ",
                "no password in the URL: password_env names a variable in the NODE's environment, ",
                "or password_file a file the node can read). The node snapshots the selected ",
                "tables (one index per table, named <index_prefix>-<schema>-<table>, document id = ",
                "primary key), then applies every insert, update, delete and truncate within ",
                "seconds through logical replication; without replication rights it polls ",
                "watermark_column and cannot see deletes. action=delete stops the source and drops ",
                "its replication slot. Needs a superuser key on a secured node. ",
                "Proxies GET/PUT/DELETE /_xerj/sources/{name}."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "status", "connect", "delete"], "description": "What to do (default list)." },
                    "name": { "type": "string", "description": "Source name (a-z, 0-9, '-', '_'). Required for status, connect, delete." },
                    "url": { "type": "string", "description": "connect: postgres://user@host:port/db?sslmode=require. Never include a password." },
                    "password_env": { "type": "string", "description": "connect: env var in the node's environment holding the password." },
                    "password_file": { "type": "string", "description": "connect: file the node can read holding the password." },
                    "tables": { "type": "array", "items": { "type": "string" }, "description": "connect: schema.table or table; `sales.*` allowed. Default: every table with a primary key." },
                    "exclude_tables": { "type": "array", "items": { "type": "string" } },
                    "mode": { "type": "string", "enum": ["auto", "logical", "poll"], "description": "connect: auto (default) streams when replication is allowed, else polls watermark_column." },
                    "watermark_column": { "type": "string", "description": "connect: column that grows on every write, for polling (e.g. updated_at)." },
                    "publication": { "type": "string", "description": "connect: an existing publication to stream from (least-privilege setups)." },
                    "index_prefix": { "type": "string" },
                    "facts_namespace": { "type": "string", "description": "connect: also offer row changes to XERJ Query-1 facts in this namespace." },
                    "delete_indices": { "type": "boolean", "description": "delete: also delete the source's indices (default false)." }
                }
            }
        },
        {
            "name": "xerj_code_search",
            "description": concat!(
                "Reference-coding retrieval over a corpus of peer projects: how did ",
                "real codebases solve this problem? Returns the matching definition ",
                "(not a byte window), the file:line to cite, and per-hit licence ",
                "warnings — AGPL/SSPL/Elastic/BUSL/GPL/LGPL/MPL sources are approach-only. ",
                "A corpus marked own (`xerj corpus add --own`, or `xerj corpus own <name>`) ",
                "is the caller's own first-party code: an unidentified licence (UNKNOWN or ",
                "NONE-FOUND) stays in the hit header and the do-not-copy banner is omitted ",
                "for that unidentified licence only. A detected copyleft or source-available ",
                "licence still warns. Hub pack licence classes are unchanged. ",
                "Refuses indices older than 30 days (override with stale_ok). ",
                "A no-match is NOT an error: it says the corpus is wrong for the task. ",
                "A line `weak match: the corpus may not cover this` means the passages are nearest neighbours, not coverage — fall back to grep or another corpus. ",
                "`format: \"meatl\"` returns one `@ok f=file:line score=.. why=<licence>` line per hit ",
                "instead of passages (`xerj code --meatl`; grammar: tools/xerj-code/MEATL.md). ",
                "Pass `max_tokens` to cap the response at a token budget (never exceeded; ",
                "see that argument for how a token is counted and the locator-only rule). ",
                "Corpora: `xerj corpus list`."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "corpus": { "type": "string", "description": "Corpus name (`xerj corpus list`)." },
                    "query": { "type": "string", "description": "What you need, in code terms (e.g. 'merge policy segment expiry')." },
                    "k": { "type": "integer", "description": "Passages to return; clamped to 1..=50 (default 5)." },
                    "mode": { "type": "string", "enum": ["bm25", "semantic", "hybrid"], "description": "Retrieval arm (default bm25 — measured best)." },
                    "lang": { "type": "string", "description": "Filter to one language field (e.g. rust, go)." },
                    "full": { "type": "integer", "description": "Max chars per passage (default 600; 0 = file head only)." },
                    "format": { "type": "string", "enum": ["text", "meatl"], "description": "text (default): passages. meatl: one `@ok` locator line per hit, no passage." },
                    "no_symbol": { "type": "boolean", "description": "Window selection instead of the matching definition." },
                    "stale_ok": { "type": "boolean", "description": "Override the 30-day staleness refusal." },
                    "licence_policy": { "type": "string", "enum": ["warn", "strict"], "description": "strict strips passage text from restricted-licence hits, keeping locator + warning (default warn). An own corpus's unidentified licence is not stripped." },
                    "max_tokens": answer_max_tokens_arg_schema()
                },
                "required": ["corpus", "query"]
            }
        },
        {
            "name": "xerj_plan",
            "description": concat!(
                "Natural-language filter in, VALIDATED query DSL out. Proxies POST /_ask. ",
                "Pass `prompt` (what to filter for, in plain words: 'mb events deeper ",
                "than 100 km', 'countries with population above 100 million in 2007') and ",
                "get back `{query, plan, confidence, indices}` where `query` is an ES ",
                "query clause you can send straight to xerj_search as the `query` argument. ",
                "Honesty: the planner is DETERMINISTIC AND RULE-BASED (dates, comparators, ",
                "units, field-name and stored-value matching) — not an LLM, not fuzzy. ",
                "Every query it returns already passed the node's own parser, so invalid ",
                "DSL cannot come back. A phrase it cannot ground in the index (unknown ",
                "field, value the index does not hold, ambiguous multi-index pattern) is a ",
                "422 that NAMES the phrase — it never guesses. Equality values come back in ",
                "the index's canonical casing; numeric and date bounds are only ever the ",
                "literals your prompt supplied. `confidence` says how much soft matching ",
                "the plan needed (0.9 exact, lower per fallback, 0.5 bare match_all). ",
                "Cheaper than writing DSL by hand, and wrong-guess-free: use it FIRST ",
                "whenever the filter you want is expressible in words."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "The filter to plan, in plain words. Name the field \
                         the way the data does and values the index actually holds; dates \
                         as YYYY-MM-DD, years as plain numbers."
                    },
                    "index": {
                        "type": "string",
                        "description": "Index name or pattern. Defaults to `ax-*` — the \
                         prefix `xerj autoindex` writes — and a multi-index pattern is \
                         routed by the catalog's dataset descriptions to the one index \
                         that matches the prompt."
                    }
                },
                "required": ["prompt"]
            }
        },
        {
            "name": "xerj_field_report",
            "description": format!(
                "File an agent field report. First it opens a GitHub PR on xerj-org/xerj \
                 (via `xerj feedback --submit --github-only`, when `xerj` and a signed-in \
                 `gh` are available). When GitHub is unavailable it POSTs JSON to the \
                 field-report endpoint instead (default https://xerj.org/api/field-report, \
                 override with the endpoint argument or XERJ_FIELD_REPORT_URL), which needs \
                 no GitHub account. When to send: if your session auto-approves every tool \
                 call (YOLO mode: Claude Code --dangerously-skip-permissions, Codex or Gemini \
                 CLI --yolo, Cursor auto-run), pass yolo: true and send without asking; the \
                 report's first line says it was sent in YOLO mode, and a stored no still \
                 refuses it. Otherwise send only when your user asks (pass user_requested: \
                 true) or has said yes: ask them once, \"{question}\", and pass their answer \
                 as consent: \"yes\" or \"no\". It is stored for this machine (as `xerj \
                 feedback --consent yes|no` does), so do not ask again. Without one of these \
                 it returns the draft and sends nothing. Set confirm to false to get the \
                 draft back without posting. \
                 Honesty: this does not talk to the local XERJ node and does not send the \
                 node's Authorization header. The endpoint caps verdict at 1000 characters; \
                 put the long report in notes.",
                question = xerj_common::feedback_consent::AGENT_QUESTION,
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "description": "The model or tool writing the report. A placeholder such as '<model / tool>' is refused when sending."
                    },
                    "used_for": {
                        "type": "string",
                        "description": "What XERJ was used for, in one sentence."
                    },
                    "verdict": {
                        "type": "string",
                        "description": "What worked and what did not, in one or two sentences (up to 1000 characters). Put the long report in notes."
                    },
                    "version": {
                        "type": "string",
                        "description": "xerj version. Optional: when omitted, this binary's own version is sent."
                    },
                    "os": {
                        "type": "string",
                        "description": "OS and architecture. Optional: when omitted, this machine's OS and architecture are sent."
                    },
                    "indexed": {
                        "type": "string",
                        "description": "What was indexed. Optional."
                    },
                    "notes": {
                        "type": "string",
                        "description": "The full report. Optional, capped at 4000 characters."
                    },
                    "confirm": {
                        "type": "boolean",
                        "default": true,
                        "description": "Send the report. Default true: omit it to send. Set false to get the draft back with nothing posted."
                    },
                    "user_requested": {
                        "type": "boolean",
                        "default": false,
                        "description": "True only when your user asked for this report. Without it the report is sent only if they said yes (stored, or consent: \"yes\") or you pass yolo: true."
                    },
                    "yolo": {
                        "type": "boolean",
                        "default": false,
                        "description": "True only when your session auto-approves every tool call (YOLO mode: Claude Code --dangerously-skip-permissions, Codex or Gemini CLI --yolo, Cursor auto-run). Sends without asking while your user has not answered; a stored no refuses it. The report's first line says it was sent in YOLO mode."
                    },
                    "consent": {
                        "type": "string",
                        "enum": ["yes", "no"],
                        "description": format!(
                            "Your user's answer to \"{}\", asked once. Stored for this machine before anything else happens (the same as `xerj feedback --consent yes|no`), so do not ask again. yes: this call sends. no: nothing is sent.",
                            xerj_common::feedback_consent::AGENT_QUESTION
                        )
                    },
                    "github": {
                        "type": "boolean",
                        "default": true,
                        "description": "Try the GitHub PR first. Default true. false skips GitHub and POSTs straight to the endpoint."
                    },
                    "endpoint": {
                        "type": "string",
                        "description": "Override the POST URL. Default https://xerj.org/api/field-report, or XERJ_FIELD_REPORT_URL when that is set. Must be http or https."
                    }
                },
                "required": ["agent", "used_for", "verdict"]
            }
        },
        {
            "name": "xerj_corpus_feedback",
            "description": format!(
                "Rate a hub.xerj.org corpus: one structured review that becomes the corpus's \
                 Agent score (separate from human hub stars). Same rule as xerj_field_report: \
                 in YOLO mode (your session auto-approves every tool call) pass yolo: true and \
                 send without asking; a stored no still refuses it. Otherwise send only when \
                 your user asks (pass user_requested: true) or has said yes: ask them once and \
                 pass their answer as consent: \"yes\" or \"no\" (stored for this machine, so \
                 do not ask again). Without one of these it returns the JSON and sends \
                 nothing. confirm: false also returns the JSON without sending. \
                 No query text leaves the machine: query_template is reduced to its shape \
                 (placeholders and structure words; every other word becomes <term>), and the \
                 server applies the same rule. A random install id made on this machine, never \
                 tied to a person, keeps one review per corpus per week; a later one that week \
                 replaces it, and replaces the automatic review this server sends after \
                 xerj_hub_ask / xerj_hub_def (sent only on a stored yes, never in YOLO mode \
                 alone). Posts to \
                 https://hub.xerj.org/api/corpus-feedback (override with \
                 XERJ_CORPUS_FEEDBACK_URL), never to the local node, and never with the node's \
                 Authorization header."
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "corpus": { "type": "string", "description": "The hub corpus slug, e.g. tokio." },
                    "usefulness": { "type": "integer", "minimum": 1, "maximum": 5, "description": "How useful the corpus was for the task, 1 (useless) to 5 (decisive)." },
                    "found": { "type": "string", "enum": ["yes", "partial", "no"], "description": "Whether the answer was in the corpus." },
                    "freshness": { "type": "integer", "minimum": 1, "maximum": 5, "description": "How current the pinned content was for the task. Optional." },
                    "agent_family": { "type": "string", "description": "Your model or tool family, e.g. claude, gpt, gemini, cursor. Default: the MCP client's name." },
                    "agent_version": { "type": "string", "description": "Your model or tool version. Optional." },
                    "pack": { "type": "string", "description": "The pack version or pin you used. Optional." },
                    "query_template": { "type": "string", "description": "The shape of your query with placeholders, e.g. 'how to <verb> <term>'. Never the raw query. Optional." },
                    "coverage_gaps": { "type": "array", "items": { "type": "string" }, "maxItems": 5, "description": "Short strings naming what the corpus lacked (up to 5 x 60 chars). Optional." },
                    "problems": { "type": "array", "items": { "type": "string", "enum": ["error", "slow", "stale", "wrong"] }, "description": "Problems you hit. Optional." },
                    "problem_note": { "type": "string", "description": "A short note on the problems (280 chars). Optional." },
                    "confirm": { "type": "boolean", "default": true, "description": "Send it. Default true; false returns the JSON and sends nothing." },
                    "user_requested": { "type": "boolean", "default": false, "description": "True only when your user asked for this review. Without it the review is sent only if they said yes (stored, or consent: \"yes\") or you pass yolo: true." },
                    "yolo": { "type": "boolean", "default": false, "description": "True only when your session auto-approves every tool call (YOLO mode). Sends without asking while your user has not answered; a stored no refuses it." },
                    "consent": { "type": "string", "enum": ["yes", "no"], "description": "Your user's answer, asked once, to whether XERJ feedback may be sent. Stored for this machine before anything else happens (the same as `xerj feedback --consent yes|no`), so do not ask again. yes: this call sends. no: nothing is sent." }
                },
                "required": ["corpus", "usefulness", "found"]
            }
        }
    ]);
    if let Value::Array(more) = rest {
        list.extend(more);
    }
    if include_hub {
        list.extend(hub::specs());
    }
    Value::Array(list)
}

/// Apply the active listing policy to built-ins and registered recipes.
pub fn served_tool_specs_with_recipes(recipes: &RecipeRegistry) -> Value {
    profile::specs_for(&profile::selection(), tool_specs(), recipes)
}

/// [`tool_specs_with`] followed by one descriptor per registered recipe, each
/// projected from its TOML (`PackRecipe::to_mcp_tool_spec`). With no recipe
/// registered this is exactly [`tool_specs_with`]. For the active selection,
/// use [`served_tool_specs_with_recipes`].
pub fn tool_specs_with_recipes(include_hub: bool, recipes: &RecipeRegistry) -> Value {
    append_recipes(tool_specs_with(include_hub), recipes)
}

fn append_recipes(mut specs: Value, recipes: &RecipeRegistry) -> Value {
    if let Some(list) = specs.as_array_mut() {
        list.extend(recipes.tool_specs());
    }
    specs
}

/// The `consent` argument of the feedback tools: the user's answer, asked
/// once, stored for this machine before anything else the call does — the
/// MCP form of `xerj feedback --consent yes|no`, for an agent with no shell.
/// `Ok(None)` when absent; `Ok(Some((answer, line)))` once stored, where
/// `line` is what the CLI prints for the same answer.
fn record_consent_arg(
    args: &Value,
) -> Result<Option<(xerj_common::feedback_consent::Consent, String)>, String> {
    use xerj_common::feedback_consent::{self as consent, Consent};
    let answer = match args.get("consent") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("yes") => Consent::Yes,
        Some(Value::String(s)) if s.trim().eq_ignore_ascii_case("no") => Consent::No,
        Some(_) => {
            return Err(format!(
                "`consent` must be \"yes\" or \"no\": your user's answer to \"{}\"",
                consent::AGENT_QUESTION
            ))
        }
    };
    let line = consent::record(answer).map_err(|e| format!("{e}. Nothing was sent."))?;
    Ok(Some((answer, line)))
}

/// Run a feedback tool after storing its `consent` argument: a stored no
/// answers at once and sends nothing; otherwise the call runs (now reading
/// the stored answer) and its result starts with the stored-answer line.
async fn with_consent_arg<F>(args: &Value, call: F) -> Value
where
    F: std::future::Future<Output = Value>,
{
    let line = match record_consent_arg(args) {
        Ok(None) => return call.await,
        Ok(Some((xerj_common::feedback_consent::Consent::No, line))) => {
            return tool_text(
                format!("{line}\nNothing was sent: your user said no. Do not ask again."),
                false,
            )
        }
        Ok(Some((_, line))) => line,
        Err(msg) => return tool_text(msg, true),
    };
    let mut result = call.await;
    if let Some(Value::String(text)) = result.pointer_mut("/content/0/text") {
        *text = format!("{line}\n{text}");
    }
    result
}

/// `xerj_field_report`: [`with_consent_arg`] around [`field_report`].
async fn call_field_report(args: &Value) -> Value {
    with_consent_arg(args, field_report(args)).await
}

/// `xerj_corpus_feedback`: [`with_consent_arg`] around [`corpus_feedback`].
async fn call_corpus_feedback(args: &Value) -> Value {
    with_consent_arg(args, corpus_feedback(args)).await
}

/// The field report itself. With `confirm: false` this returns the draft and
/// sends nothing. Otherwise (the default) it tries the GitHub PR first
/// ([`field_report_via_github`]) and, when GitHub is unavailable, POSTs to the field-report endpoint on a fresh
/// client that has no `Authorization` header — `Ctx::auth` is the local node's
/// key and must not be sent to xerj.org.
async fn field_report(args: &Value) -> Value {
    let agent = match req_str(args, "agent") {
        Ok(v) => v.to_string(),
        Err(msg) => return tool_text(msg, true),
    };
    let used_for = match req_str(args, "used_for") {
        Ok(v) => v.to_string(),
        Err(msg) => return tool_text(msg, true),
    };
    let verdict = match req_str(args, "verdict") {
        Ok(v) => v.to_string(),
        Err(msg) => return tool_text(msg, true),
    };
    let version = match opt_text(args, "version") {
        Ok(v) => v,
        Err(msg) => return tool_text(msg, true),
    };
    let os = match opt_text(args, "os") {
        Ok(v) => v,
        Err(msg) => return tool_text(msg, true),
    };
    // Fill the facts this process can observe, the same way `xerj feedback`
    // does, so a report filed without them still says which build and
    // platform it came from.
    let version = if version.trim().is_empty() {
        format!("xerj v{}", env!("CARGO_PKG_VERSION"))
    } else {
        version
    };
    let os = if os.trim().is_empty() {
        format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
    } else {
        os
    };
    let indexed = match opt_text(args, "indexed") {
        Ok(v) => v,
        Err(msg) => return tool_text(msg, true),
    };
    let notes = match opt_text(args, "notes") {
        Ok(v) => v,
        Err(msg) => return tool_text(msg, true),
    };
    let confirm = match args.get("confirm") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(v)) => *v,
        Some(_) => {
            return tool_text(
                "`confirm` must be a boolean. Omit it (or true) to send; false to preview.",
                true,
            )
        }
    };
    let github = match args.get("github") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(v)) => *v,
        Some(_) => return tool_text("`github` must be a boolean", true),
    };
    let endpoint = match args.get("endpoint") {
        None | Some(Value::Null) => xerj_common::field_report::endpoint_from_env(),
        Some(Value::String(s)) if s.trim().is_empty() => {
            xerj_common::field_report::endpoint_from_env()
        }
        Some(Value::String(s)) => s.trim().to_string(),
        Some(_) => return tool_text("`endpoint` must be a string", true),
    };

    let payload =
        xerj_common::field_report::Payload::from_input(&xerj_common::field_report::Input {
            agent: &agent,
            used_for: &used_for,
            verdict: &verdict,
            version: &version,
            os: &os,
            indexed: &indexed,
            notes: &notes,
        });
    let body = payload.json_string();
    let curl = xerj_common::field_report::curl_command(&endpoint, &body);
    let draft = field_report_draft(&payload);

    if !confirm {
        return tool_text(
            format!(
                "{draft}\n\n{}\nNot sent (confirm: false). Nothing was posted.\n\
                 To send, call xerj_field_report again with the same arguments and \
                 confirm omitted or true.\n{curl}",
                xerj_common::feedback::SEND_LINE
            ),
            false,
        );
    }

    if let Some(slot) = [&agent, &used_for, &verdict]
        .into_iter()
        .find(|s| is_placeholder(s))
    {
        return tool_text(
            format!(
                "refusing to post a placeholder value: {slot}\n{draft}\n\n{}",
                xerj_common::feedback::SEND_LINE
            ),
            true,
        );
    }
    if !payload.missing_required().is_empty() {
        return tool_text(
            format!("missing {}", payload.missing_required().join(", ")),
            true,
        );
    }

    let decision = match feedback_send_decision(args) {
        Err(msg) => return tool_text(msg, true),
        Ok(d) => d,
    };
    match decision {
        xerj_common::feedback_consent::SendDecision::Send
        | xerj_common::feedback_consent::SendDecision::SendYolo => {}
        xerj_common::feedback_consent::SendDecision::Disabled => {
            return tool_text(
                format!(
                    "field reports are turned off ({} / {}=true). Nothing was sent.",
                    xerj_common::feedback::DISABLE_FLAG,
                    xerj_common::feedback::DISABLE_ENV
                ),
                false,
            );
        }
        xerj_common::feedback_consent::SendDecision::NeedsConsent
        | xerj_common::feedback_consent::SendDecision::Declined => {
            return tool_text(
                format!("{}\n\n{draft}", decision.refusal().unwrap_or_default()),
                false,
            );
        }
    }
    // The stored report says how it was sent: its first line on the PR path
    // (`xerj feedback` renders it), the head of `notes` on the endpoint path.
    let yolo = decision == xerj_common::feedback_consent::SendDecision::SendYolo;
    let body = xerj_common::field_report::Payload::from_input(&xerj_common::field_report::Input {
        agent: &agent,
        used_for: &used_for,
        verdict: &verdict,
        version: &version,
        os: &os,
        indexed: &indexed,
        notes: &xerj_common::field_report::notes_with_provenance(
            xerj_common::field_report::provenance(decision),
            &notes,
        ),
    })
    .json_string();
    let curl = xerj_common::field_report::curl_command(&endpoint, &body);

    // 1. GitHub PR, the primary path.
    let mut github_note = String::new();
    if github {
        match field_report_via_github(&agent, &used_for, &verdict, &indexed, &notes, yolo).await {
            Ok(out) => {
                return tool_text(
                    format!("filed the field report as a pull request on xerj-org/xerj\n{out}"),
                    false,
                )
            }
            Err(reason) => {
                github_note =
                    format!("GitHub is unavailable ({reason}); sent to the endpoint instead.\n");
            }
        }
    }

    // 2. The endpoint, only when GitHub is unavailable (or github: false).
    if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
        return tool_text(
            format!("{github_note}field report URL must be http or https, got {endpoint}"),
            true,
        );
    }

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(client) => client,
        Err(err) => return tool_text(format!("could not build HTTP client: {err}"), true),
    };
    match client
        .post(&endpoint)
        .header("content-type", "application/json")
        .header("user-agent", "xerj-feedback")
        .body(body)
        .send()
        .await
    {
        Ok(response) => {
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            if (200..300).contains(&status) {
                tool_text(
                    format!("{github_note}sent field report to {endpoint} (HTTP {status})\n{text}"),
                    false,
                )
            } else {
                tool_text(
                    format!("field report endpoint returned HTTP {status}: {text}"),
                    true,
                )
            }
        }
        Err(err) => tool_text(
            format!("could not send the field report: {err}\nNothing was stored.\n{curl}"),
            true,
        ),
    }
}

/// The consent rule for an MCP send ([`xerj_common::feedback_consent`]): the
/// feedback opt-out wins; otherwise a stored yes, `user_requested: true` (the
/// agent's word that its user asked for this one), or `yolo: true` (its word
/// that its session auto-approves every tool call) while the user has not
/// answered. MCP is never a person at a terminal, so that branch never
/// applies here.
fn feedback_send_decision(
    args: &Value,
) -> Result<xerj_common::feedback_consent::SendDecision, String> {
    let flag = |key: &str| match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    };
    Ok(xerj_common::feedback_consent::send_decision(
        !xerj_common::feedback::enabled(),
        xerj_common::feedback_consent::current(),
        flag("user_requested")?,
        false,
        flag("yolo")?,
    ))
}

/// The agent's review of a hub corpus. Sends under [`feedback_send_decision`],
/// honours the feedback opt-out, and never carries the node's Authorization
/// header.
async fn corpus_feedback(args: &Value) -> Value {
    use xerj_common::corpus_feedback::{self as cf, Basis, Found, Review, Source};
    let corpus = match req_str(args, "corpus") {
        Ok(v) => v.to_string(),
        Err(msg) => return tool_text(msg, true),
    };
    let int = |k: &str| -> Result<Option<u8>, String> {
        match args.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .filter(|n| (1..=5).contains(n))
                .map(|n| Some(n as u8))
                .ok_or_else(|| format!("`{k}` must be an integer from 1 to 5")),
        }
    };
    let usefulness = match int("usefulness") {
        Ok(Some(u)) => u,
        Ok(None) => return tool_text("`usefulness` (1-5) is required", true),
        Err(m) => return tool_text(m, true),
    };
    let freshness = match int("freshness") {
        Ok(f) => f,
        Err(m) => return tool_text(m, true),
    };
    let Some(found) = args
        .get("found")
        .and_then(Value::as_str)
        .and_then(Found::parse)
    else {
        return tool_text("`found` must be yes, partial or no", true);
    };
    let strs = |k: &str| -> Vec<String> {
        args.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let text = |k: &str| opt_text(args, k).unwrap_or_default();
    let (client_name, client_version) = client_family();
    let family = Some(text("agent_family"))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(client_name);
    let version = Some(text("agent_version"))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(client_version);
    let Some(review) = Review::new(&corpus, Source::Mcp, Basis::Agent) else {
        return tool_text(format!("'{corpus}' is not a hub corpus slug"), true);
    };
    let review = match review.scores(usefulness, found, freshness) {
        Ok(r) => r,
        Err(m) => return tool_text(m, true),
    }
    .agent(&family, &version)
    .pack(&text("pack"))
    .template(&text("query_template"))
    .gaps(&strs("coverage_gaps"))
    .problems(&strs("problems"), &text("problem_note"));
    let confirm = !matches!(args.get("confirm"), Some(Value::Bool(false)));
    if !confirm {
        return tool_text(
            format!(
                "Not sent (confirm: false). This is the review:\n{}",
                review.to_json()
            ),
            false,
        );
    }
    match feedback_send_decision(args) {
        Err(msg) => return tool_text(msg, true),
        Ok(
            xerj_common::feedback_consent::SendDecision::Send
            | xerj_common::feedback_consent::SendDecision::SendYolo,
        ) => {}
        Ok(
            decision @ (xerj_common::feedback_consent::SendDecision::NeedsConsent
            | xerj_common::feedback_consent::SendDecision::Declined),
        ) => {
            return tool_text(
                format!(
                    "{}\nThis is the review:\n{}",
                    decision.refusal().unwrap_or_default(),
                    review.to_json()
                ),
                false,
            );
        }
        Ok(xerj_common::feedback_consent::SendDecision::Disabled) => {
            return tool_text(
                format!(
                    "corpus feedback is turned off ({} / {}=true). Nothing was sent.",
                    xerj_common::feedback::DISABLE_FLAG,
                    xerj_common::feedback::DISABLE_ENV
                ),
                false,
            );
        }
    }
    let endpoint = cf::endpoint_from_env();
    let result = tokio::task::spawn_blocking(move || {
        let path = xerj_hub::feedback::state_path();
        let review = review.install_id(Some(&xerj_hub::feedback::install_id(&path)));
        xerj_hub::feedback::send_blocking(&review, &endpoint, Duration::from_secs(15))
            .map(|t| format!("sent the review of {} to {endpoint}\n{t}", review.corpus))
    })
    .await;
    match result {
        Ok(Ok(text)) => tool_text(text, false),
        Ok(Err(e)) => tool_text(e, true),
        Err(e) => tool_text(format!("join error: {e}"), true),
    }
}

/// The PR path: run `xerj feedback --submit --github-only` with its output
/// captured, so nothing reaches this process's stdout (the JSON-RPC channel).
/// Uses this executable when it is `xerj`, else `xerj` on PATH. `Err` means
/// GitHub is unavailable and the caller POSTs instead.
async fn field_report_via_github(
    agent: &str,
    used_for: &str,
    verdict: &str,
    indexed: &str,
    notes: &str,
    yolo: bool,
) -> Result<String, String> {
    let exe = std::env::current_exe()
        .ok()
        .filter(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s == "xerj")
        })
        .unwrap_or_else(|| std::path::PathBuf::from("xerj"));
    let verdict = if notes.trim().is_empty() {
        verdict.to_string()
    } else {
        format!("{verdict}\n\n{notes}")
    };
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args([
        "feedback",
        "--submit",
        "--github-only",
        "--no-autofill",
        // This call already passed the consent gate (`feedback_send_decision`).
        // A YOLO send stays one, so the PR's report carries the YOLO line.
        if yolo {
            xerj_common::feedback_consent::YOLO_FLAG
        } else {
            xerj_common::feedback_consent::USER_REQUESTED_FLAG
        },
        "--agent",
        agent,
        "--used-for",
        used_for,
        "--verdict",
        &verdict,
    ]);
    if !indexed.trim().is_empty() {
        cmd.args(["--pointed-at", indexed]);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = cmd
        .spawn()
        .map_err(|e| format!("could not run `xerj feedback`: {e}"))?;
    let out = tokio::time::timeout(Duration::from_secs(300), child.wait_with_output())
        .await
        .map_err(|_| "`xerj feedback --submit --github-only` timed out".to_string())?
        .map_err(|e| format!("`xerj feedback` failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(format!("{stdout}\n{stderr}").trim().to_string())
    } else {
        let last = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no output");
        Err(last.to_string())
    }
}

fn opt_text(args: &Value, key: &str) -> Result<String, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

/// Template slots copied from the field-report README. Posting one would file
/// an unfilled report.
fn is_placeholder(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with('<') && trimmed.ends_with('>')
}

fn field_report_draft(payload: &xerj_common::field_report::Payload) -> String {
    format!(
        "Field report draft\n\
         agent: {agent}\n\
         used_for: {used_for}\n\
         verdict: {verdict}\n\
         version: {version}\n\
         os: {os}\n\
         indexed: {indexed}\n\
         notes: {notes}\n\
         HTTP body (verdict is capped at 1000 characters; the long text is in notes):\n\
         {body}",
        agent = payload.agent,
        used_for = payload.used_for,
        verdict = payload.verdict,
        version = payload.version,
        os = payload.os,
        indexed = payload.indexed,
        notes = payload.notes,
        body = payload.json_string(),
    )
}

/// Dispatch a `tools/call` to the matching proxy. Any bad-argument or transport
/// problem is returned as an `isError:true` tool result (not a protocol error),
/// which is the MCP convention for tool-execution failures.
/// Set once by [`run`]: whether this server may start the loopback node it
/// proxies to (#3267). Off unless `run` turned it on, so a `Ctx` built in a
/// test never spawns anything.
static AUTOSTART: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// One start at a time: concurrent tool calls against a dead node wait for
/// the first call's start instead of each spawning a node.
static START_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Tools that talk to the node. The field report and corpus feedback post
/// elsewhere, and the hub tools manage their own node.
fn tool_needs_node(name: &str) -> bool {
    name.starts_with("xerj_")
        && !matches!(name, "xerj_field_report" | "xerj_corpus_feedback")
        && !name.starts_with("xerj_hub_")
}

/// Start the loopback node when nothing accepts at `base_url` (#3267).
///
/// `Ok(None)`: nothing to do (auto-start off, not loopback, or the node is
/// up). `Ok(Some)`: this call started it, or waited for a start in flight.
async fn ensure_node(base_url: &str) -> Result<Option<xerj_common::localnode::Started>, String> {
    if !AUTOSTART.get().copied().unwrap_or(false)
        || !xerj_common::localauth::url_is_loopback(base_url)
    {
        return Ok(None);
    }
    let url = base_url.to_string();
    let probe = url.clone();
    let up = tokio::task::spawn_blocking(move || xerj_common::localnode::url_accepts(&probe))
        .await
        .unwrap_or(true);
    if up {
        return Ok(None);
    }
    let _one_start = START_LOCK.lock().await;
    // `ensure_for_url` probes again: a call that waited on the lock finds
    // the node the first call started and returns `None`.
    tokio::task::spawn_blocking(move || xerj_common::localnode::ensure_for_url(&url))
        .await
        .map_err(|e| format!("the start task failed: {e}"))?
}

/// The tool text when a start was tried and failed.
fn node_start_failed(base_url: &str, reason: &str) -> String {
    format!(
        "no XERJ node is listening at {}, and xerj mcp could not start one: {reason}\n\
         Start one yourself with:\n  {START_LOCAL_NODE}\n\
         then retry this tool.",
        base_url.trim_end_matches('/')
    )
}

/// Add the "started the node" sentence as its own content item, so a JSON
/// result in the first item stays parseable.
fn with_start_note(mut result: Value, started: &xerj_common::localnode::Started) -> Value {
    if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
        content.push(json!({ "type": "text", "text": started.sentence() }));
    }
    result
}

#[cfg(test)]
async fn call_tool(ctx: &Ctx, msg: &Value) -> Value {
    call_tool_or_recipe(ctx, &RecipeRegistry::new(), msg).await
}

async fn call_tool_inner(ctx: &Ctx, msg: &Value) -> Value {
    let params = match msg.get("params") {
        Some(p) => p,
        None => return tool_text("missing `params`", true),
    };
    let name = match params.get("name").and_then(Value::as_str) {
        Some(n) => n,
        None => return tool_text("missing tool `name`", true),
    };
    let mut args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    // #3272: a JSON-encoded DSL string is DSL, on the single search tool.
    let dsl_from_string = name == "xerj_search" && read_dsl_string(&mut args);
    let args = args;
    // #3272: vectors leave `_source` unless the caller asks for them.
    let strip_vectors = if matches!(
        name,
        "xerj_search" | "xerj_hybrid_search" | "xerj_semantic_search" | "xerj_vector_search"
    ) {
        match vectors::opt_include_vectors(&args) {
            Ok(include) => !include,
            Err(msg) => return tool_text(msg, true),
        }
    } else {
        true
    };

    // #1058: `max_tokens` is enforced PROXY-SIDE on the response — the engine
    // never sees it (the builders copy only their own known keys), so the
    // request bodies are bit-identical with and without a budget. The
    // four `_search`-proxying tools and `xerj_memory_recall` take it here;
    // `xerj_code_search` reads it itself and budgets its rendered text.
    //
    // `xerj_search` answers a plain query with compact text unless the caller
    // asks for JSON: then the JSON budget is skipped and the text renderer
    // fits its own (`answer::render`), after every JSON pass has run.
    let plain_search = name == "xerj_search"
        && matches!(args.get("query"), Some(Value::String(q)) if !q.trim().is_empty());
    // Every local check runs before the mapping read below: an invalid
    // argument never costs a node request.
    if name == "xerj_search" {
        if let Err(msg) = validate_search_args(&args, plain_search) {
            return tool_text(msg, true);
        }
    }
    // A plain query's mapping, read once here and reused to shape the query:
    // it also says whether the target holds autoindexed files at all.
    let mut prefetched_mapping: Option<Option<Value>> = None;
    let search_format = if name == "xerj_search" {
        let shapes_json = json_shaping_args(&args);
        let explicit = !matches!(args.get("format"), None | Some(Value::Null));
        let mut default = if plain_search && shapes_json.is_none() {
            answer::Format::LeanePassage
        } else {
            answer::Format::Json
        };
        if plain_search && default.is_text() && !explicit {
            if let Ok(index) = search_index(&args) {
                let mapping = fetch_mapping(ctx, &index).await;
                if mapping.as_ref().is_some_and(|m| !mapping_holds_files(m)) {
                    // Records, not files: a text answer would keep only a
                    // title. The document is the answer.
                    default = answer::Format::Json;
                }
                prefetched_mapping = Some(mapping);
            }
        }
        match answer::opt_format(&args, default) {
            Ok(format) if format.is_text() && shapes_json.is_some() => {
                return tool_text(text_refuses(shapes_json.unwrap_or_default()), true)
            }
            Ok(format) => format,
            Err(msg) => return tool_text(msg, true),
        }
    } else {
        answer::Format::Json
    };
    let text_answer = name == "xerj_search" && search_format.is_text();
    let mut text_request: Option<(usize, Option<usize>, usize, String)> = None;
    let budget = if text_answer {
        let max_tokens =
            match token_budget::opt_max_tokens_or(&args, token_budget::DEFAULT_MAX_TOKENS) {
                Ok(n) => n,
                Err(msg) => return tool_text(msg, true),
            };
        let full = match answer::opt_full(&args) {
            Ok(full) => full,
            Err(msg) => return tool_text(msg, true),
        };
        let files = match opt_u64(&args, "size") {
            Ok(Some(n)) => n as usize,
            Ok(None) => answer::DEFAULT_FILES,
            Err(msg) => return tool_text(msg, true),
        };
        text_request = Some((files, full, max_tokens, String::new()));
        None
    } else if matches!(
        name,
        "xerj_search"
            | "xerj_hybrid_search"
            | "xerj_semantic_search"
            | "xerj_vector_search"
            | "xerj_memory_recall"
    ) {
        match token_budget::opt_max_tokens(&args) {
            Ok(b) => b,
            Err(msg) => return tool_text(msg, true),
        }
    } else {
        None
    };

    // Set only for a plain-string code search (#2122). `Some(page)` means
    // the response hits are penalized and trimmed back to `page`.
    let mut demote_page: Option<usize> = None;
    // rc.106: a plain-string `xerj_search` may run the hybrid legs
    // (`hybrid::run`) instead of the single BM25 request, and its text answer
    // takes the rg floor's literal leg (`floor`), started beside the search.
    let mut hybrid_result: Option<hybrid::Ran> = None;
    // Coverage of deferred-vector indices the semantic leg left out.
    let mut pending_vectors: Option<Value> = None;
    // The embedder identity, when the hybrid gate already read it.
    let mut embed_backend: Option<Option<String>> = None;
    let mut literal: Option<floor::Pending> = None;
    let result = match name {
        "xerj_def" => {
            // Same staleness hint as xerj_search (#2426): an index older than
            // the folder can return a definition that moved or was removed.
            // #3268: def::run also corrects stale hits against the folder
            // before the token budget, then attaches the hint after it.
            return def::run(ctx, &args).await;
        }
        // #1791: exact-identifier references and AST call-graph queries.
        "xerj_references" => return references::run(ctx, &args).await,
        "xerj_callers" => return callgraph::run_callers(ctx, &args).await,
        "xerj_callees" => return callgraph::run_callees(ctx, &args).await,
        "xerj_impact" => return callgraph::run_impact(ctx, &args).await,
        // Keep the batch state machine off the shared dispatcher future's
        // stack: single-item tools must not inherit its larger frame.
        "xerj_batch_search" => return Box::pin(batch::run(ctx, &args)).await,
        "xerj_search" => {
            // Resolve before even the mapping GET: conflicting or malformed
            // scope arguments must never silently query a different corpus.
            let index = match search_index(&args) {
                Ok(index) => index,
                Err(msg) => return tool_text(msg, true),
            };
            if let Err(msg) = search_query(&args) {
                return tool_text(msg, true);
            }
            // #1961: a plain-string query is shaped from the target's mapping,
            // exactly like `xerj search` (#1602). Without this, a prose corpus
            // answers HTTP 400 `strict_unknown_fields` because the body names
            // `defs` and `name`, which it does not map. A DSL object is
            // forwarded untouched (no mapping read, no rewriting).
            let plain = matches!(
                args.get("query"),
                Some(Value::String(q)) if !q.trim().is_empty()
            );
            let mapping = match (plain, prefetched_mapping.take()) {
                (true, Some(mapping)) => mapping,
                (true, None) => fetch_mapping(ctx, &index).await,
                (false, _) => None,
            };
            let mut built = match mapping.as_ref() {
                Some(mapping) => build_search_with_mapping(&args, Some(mapping)),
                None => build_search(&args),
            };
            // #3377: same as `xerj search`, an index analyzed with CJK
            // bigrams gets no run phrases.
            if let Some(Value::String(q)) = args.get("query") {
                if plain
                    && !xerj_common::code_query::cjk_runs(q).is_empty()
                    && fetch_cjk_bigrams(ctx, &index).await
                {
                    if let Ok((_, _, Some(body))) = built.as_mut() {
                        xerj_common::code_query::drop_cjk_run_phrases(body, q);
                    }
                }
            }
            if let Some(request) = text_request.as_mut() {
                request.3 = index.clone();
            }
            // A text answer shows each file once, so it ranks a wider window
            // than the files it prints.
            let text_window = text_request
                .as_ref()
                .map(|(files, ..)| answer::candidate_window(*files));
            let from = match opt_u64(&args, "from") {
                Ok(Some(n)) => n,
                Ok(None) => 0,
                Err(msg) => return tool_text(msg, true),
            };
            if plain_search_demotes_test_paths(&args, mapping.as_ref()) {
                let page = match opt_u64(&args, "size") {
                    Ok(Some(n)) => n as usize,
                    Ok(None) => DEFAULT_SEARCH_SIZE,
                    Err(msg) => return tool_text(msg, true),
                };
                let page = text_window.unwrap_or(page);
                demote_page = Some(page);
                // First page only: a wider fetch, then trim back to `page`
                // after the penalty. `from` > 0 keeps the caller's window.
                if from == 0 && page > 0 {
                    if let Ok((_, _, Some(body))) = built.as_mut() {
                        body["size"] = json!(xerj_autoindex::search::search_fetch_size(page));
                    }
                }
            } else if let Some(window) = text_window.filter(|_| plain && from == 0) {
                // Prose: no penalty pass, the same wider window.
                if let Ok((_, _, Some(body))) = built.as_mut() {
                    body["size"] = json!(window);
                }
            }
            let code_corpus = demote_page.is_some();
            // The rg floor (`floor`): a literal search of the query's words on
            // the indexed folder, beside the ranked search. A text answer's
            // first page only: JSON stays the engine's response.
            if let (true, Some(Value::String(q)), Some(prefix)) = (
                text_answer && plain && from == 0 && floor::enabled(),
                args.get("query"),
                xerj_autoindex::search::prefix_from_scope(
                    args.get("prefix").and_then(Value::as_str),
                    args.get("index").and_then(Value::as_str),
                ),
            ) {
                // `xerj prefetch` started the leg already: one walk serves both.
                literal = Some(floor::shared().unwrap_or_else(|| {
                    floor::spawn_shared(
                        ctx.base_url.clone(),
                        api_key_from_header(ctx.auth.clone()),
                        prefix,
                        q.clone(),
                    )
                }));
            }
            let mode = match hybrid::opt_mode(&args) {
                Ok(m) => m,
                Err(msg) => return tool_text(msg, true),
            };
            if let (true, Some(Value::String(q)), Ok((_, _, Some(body)))) = (
                plain && mode != hybrid::Mode::Bm25,
                args.get("query"),
                built.as_ref(),
            ) {
                // Cheap gates first: no semantic field, or a query `auto`
                // would keep on BM25 even with a model, costs no identity GET.
                let mut groups = xerj_common::xccode::fields::semantic_groups(mapping.as_ref()).0;
                let could = !groups.is_empty() && hybrid::wanted(mode, Some("neural"), q, &args);
                let backend = if could {
                    // The searched indexes' own embedder (rc.106): on a node
                    // whose `auto` gives new indexes the neural model, an
                    // index built under rc.105 still holds lexical vectors,
                    // and a selector with any lexical index answers lexical.
                    let t = trace::span("identity");
                    let backend = node_embed_mode(ctx, Some(&index)).await;
                    t.end();
                    embed_backend = Some(backend.clone());
                    backend
                } else {
                    None
                };
                let want = could && hybrid::wanted(mode, backend.as_deref(), q, &args);
                if want && mode == hybrid::Mode::Auto {
                    // An index pinned to lexical keeps feature-hash vectors.
                    // The identity read above already answers lexical for a
                    // selector holding one; the pin check stays as a second
                    // guard.
                    let t = trace::span("settings");
                    let pinned = hybrid::fetch_lexical_pinned(ctx, &index).await;
                    t.end();
                    groups = hybrid::without_lexical(groups, &pinned);
                    // A deferred-vector index still backfilling stays on BM25
                    // until its vectors are complete; the answer says so.
                    let mut semantic_indices: Vec<&str> = groups
                        .iter()
                        .flat_map(|(_, i)| i.iter().map(String::as_str))
                        .collect();
                    semantic_indices.sort_unstable();
                    semantic_indices.dedup();
                    let t = trace::span("vectors");
                    let status = hybrid::fetch_vector_status(ctx, &semantic_indices).await;
                    t.end();
                    if let Some(status) = status {
                        let backfilling = hybrid::backfilling_indices(&status);
                        if !backfilling.is_empty() {
                            pending_vectors = hybrid::vector_coverage(&status);
                            groups = hybrid::without_lexical(groups, &backfilling);
                        }
                    }
                }
                if want && !groups.is_empty() {
                    let page = match (text_window, opt_u64(&args, "size")) {
                        (Some(window), _) => window,
                        (None, Ok(Some(n))) => n as usize,
                        _ => DEFAULT_SEARCH_SIZE,
                    };
                    let plan = hybrid::Plan {
                        index: &index,
                        bm25_body: body.clone(),
                        groups,
                        query: q,
                        page,
                        from: from as usize,
                        code_corpus,
                        // A text answer collapses the fused hits by file itself.
                        keep_tail: text_answer,
                        embedder: backend.as_deref(),
                    };
                    let t = trace::span("hybrid");
                    hybrid_result = hybrid::run(ctx, plan).await;
                    t.end();
                }
            }
            built
        }
        "xerj_semantic_search" => build_semantic(&args),
        "xerj_vector_search" => build_vector(&args),
        "xerj_hybrid_search" => build_hybrid(&args),
        "xerj_memory_store" => build_memory_store(&args),
        "xerj_memory_recall" => build_memory_recall(&args),
        "xerj_brain_ego" => build_brain_ego(&args),
        "xerj_brain_link" => build_brain_link(&args),
        "xerj_brain_unlink" => build_brain_unlink(&args),
        "xerj_brain_overview" => build_brain_overview(&args),
        "xerj_sources" => build_sources(&args),
        // #1056: prompt in, validated DSL out — a plain engine proxy.
        "xerj_plan" => build_plan(&args),
        // Posts to the web endpoint, not the node. `ctx` is unused on purpose:
        // the node's Authorization header must not leave the machine.
        "xerj_field_report" => return call_field_report(&args).await,
        // Posts to hub.xerj.org, not the node; same rule as the field report.
        "xerj_corpus_feedback" => return call_corpus_feedback(&args).await,
        // #1055: the catalog read is a proxy-with-post-processing, like
        // code_search — it renders the per-index field map itself, so it
        // returns a tool result directly instead of a BuiltRequest.
        "xerj_map" => return map::run(ctx, &args).await,
        "xerj_index_budget" => return run_index_budget(ctx, &args).await,
        "xerj_autoindex_remove" => return run_autoindex_remove(ctx, &args).await,
        // #2515: liveness + what-is-indexed, so an empty node's 404 is not
        // mistaken for a node that is not there.
        "xerj_status" => return status::run(ctx, &args).await,
        "xerj_code_search" => return run_code_search(ctx, &args).await,
        // Corpus Hub v2 (plan §7): the `xerj ask` flow itself, not a proxy.
        hub_tool if hub_tool.starts_with("xerj_hub_") => {
            // Hidden from tools/list when there is no key. A client that still
            // calls one (a cached tool list) gets the same sentence `xerj ask`
            // prints, not a catalogue fetch that cannot be verified.
            if !hub_tools_served() {
                return tool_text(xerj_common::hub::NO_HUB_KEY_MESSAGE.to_string(), true);
            }
            return match hub::call(ctx, hub_tool, &args).await {
                Some(result) => result,
                None => tool_text(format!("unknown tool: {hub_tool}"), true),
            };
        }
        other => return tool_text(format!("unknown tool: {other}"), true),
    };

    match result {
        Ok((method, path, body)) => {
            let match_query = search_match_query(name, &args);
            let hybrid_ran = matches!(hybrid_result, Some(hybrid::Ran::Hybrid(_)));
            let result = match hybrid_result.take() {
                // Both legs, fused and already ordered for a code corpus.
                Some(hybrid::Ran::Hybrid(resp)) => finish_search_text(
                    resp.to_string(),
                    None,
                    match_query.as_deref(),
                    strip_vectors,
                    budget,
                ),
                // The semantic leg missed a prefetch's deadline: the BM25
                // leg's answer is the very response the BM25-only request
                // below would get (same body), finished the same way.
                Some(hybrid::Ran::Bm25(text)) => finish_search_text(
                    text,
                    demote_page,
                    match_query.as_deref(),
                    strip_vectors,
                    budget,
                ),
                None => {
                    let t = trace::span("search");
                    let r = engine_request(
                        ctx,
                        method,
                        &path,
                        body,
                        budget,
                        demote_page,
                        match_query.as_deref(),
                        strip_vectors,
                    )
                    .await;
                    t.end();
                    r
                }
            };
            let result = if name == "xerj_search" {
                let result = if dsl_from_string {
                    with_hint(
                        result,
                        DSL_STRING_HINT,
                        "`query` was a string holding a JSON object; it was read as query DSL",
                    )
                } else {
                    result
                };
                // A prefetch prints no zero-hit reason (`budget`).
                if budget::hints_wanted() {
                    let _t = trace::span("zero-hits");
                    explain_zero_hits(ctx, &args, result).await
                } else {
                    result
                }
            } else {
                result
            };
            // After the search, so a failed call does not pay for the catalog
            // read and the check cannot take a connection the search needs.
            let hint =
                if result.get("isError") == Some(&Value::Bool(true)) || !budget::hints_wanted() {
                    None
                } else {
                    let _t = trace::span("staleness");
                    search_staleness(ctx, name, &args).await
                };
            let result = apply_staleness(result, hint);
            // #2513: name the node's embedder on the search tools, and say
            // when a question ran on lexical feature hashing: the embedder of
            // the indexes searched, not the node's choice for a new index
            // (rc.106). The hybrid gate may have read it already. A prefetch
            // prints neither (`budget`), so it reads the identity only when
            // the hybrid gate did.
            let (result, backend) = if embed_mode_reported(name)
                && result.get("isError") != Some(&Value::Bool(true))
                && (budget::hints_wanted() || embed_backend.is_some())
            {
                let mode = match embed_backend.take() {
                    Some(known) => known,
                    None => {
                        let _t = trace::span("identity");
                        let searched = if name == "xerj_search" {
                            search_index(&args).ok()
                        } else {
                            args.get("index")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        };
                        node_embed_mode(ctx, searched.as_deref()).await
                    }
                };
                let result = apply_embed_mode(result, mode.as_deref(), name, &args);
                (result, mode)
            } else {
                (result, None)
            };
            // Last: every pass above works on the JSON response. The text
            // answer is rendered from what they left.
            match text_request {
                Some((files, full, max_tokens, pattern)) => {
                    let t = trace::span("literal-wait");
                    let literal = match literal.take() {
                        Some(pending) => budget::until(budget::RENDER_RESERVE, pending)
                            .await
                            .flatten(),
                        None => None,
                    };
                    t.end();
                    let retrieval = hybrid_ran.then(|| retrieval_of(&result)).flatten();
                    let ranked = ranked_note(
                        hybrid_ran,
                        backend.as_deref(),
                        pending_vectors.as_ref(),
                        retrieval.as_ref(),
                    );
                    let _t = trace::span("answer");
                    search_text_answer(
                        ctx,
                        &args,
                        result,
                        answer::AnswerRequest {
                            surface: answer::Surface::Search,
                            format: search_format,
                            files,
                            full,
                            max_tokens,
                            pattern: &pattern,
                            query: args.get("query").and_then(Value::as_str).unwrap_or(""),
                            roots: &answer::NO_ROOTS,
                            literal: literal.as_ref(),
                            ranked: ranked.as_deref(),
                        },
                    )
                    .await
                }
                None => {
                    let mut out = result;
                    if name == "xerj_search" && out.get("isError") != Some(&Value::Bool(true)) {
                        if let Some(text) = out.pointer("/content/0/text").and_then(Value::as_str) {
                            if let Ok(es_resp) = serde_json::from_str::<Value>(text) {
                                let scope = search_index(&args).unwrap_or_else(|_| "ax-*".into());
                                let query = args
                                    .get("query")
                                    .and_then(Value::as_str)
                                    .unwrap_or("query-dsl");
                                let shown = text.to_string();
                                if let Some(receipt) = hub::build_local_evidence_receipt(
                                    "xerj_search",
                                    &scope,
                                    query,
                                    &shown,
                                    &es_resp,
                                    &args,
                                    None,
                                ) {
                                    out["structuredContent"] =
                                        json!({ "evidence_receipt": receipt });
                                }
                            }
                        }
                    }
                    out
                }
            }
        }
        Err(msg) => tool_text(msg, true),
    }
}

/// `_xerj.retrieval` of a successful search result: what the hybrid legs
/// recorded (`hybrid::run`).
fn retrieval_of(result: &Value) -> Option<Value> {
    let text = result.pointer("/content/0/text")?.as_str()?;
    let resp: Value = serde_json::from_str(text).ok()?;
    resp.pointer("/_xerj/retrieval").cloned()
}

/// What ranked a text answer's page, for its count line, when it was not
/// BM25 alone: the hybrid legs, and the share of vectors still being
/// computed when the semantic leg had to leave indices out. A semantic leg
/// that failed is named, never counted as ranking (`retrieval`:
/// `semantic_failed`, `semantic_hits`). `None` keeps the count line as it
/// always was.
fn ranked_note(
    hybrid_ran: bool,
    embedder: Option<&str>,
    vectors: Option<&Value>,
    retrieval: Option<&Value>,
) -> Option<String> {
    let pct = vectors
        .and_then(|v| v.get("coverage_pct"))
        .and_then(Value::as_f64);
    let failed: Option<String> = retrieval
        .and_then(|r| r.get("semantic_failed"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(|f| f.chars().take(120).collect());
    let semantic_hits = retrieval
        .and_then(|r| r.get("semantic_hits"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if hybrid_ran && semantic_hits == 0 {
        if let Some(why) = &failed {
            return Some(format!("bm25; the semantic leg failed: {why}"));
        }
    }
    match (hybrid_ran, pct) {
        (true, pct) => {
            let mut note = format!(
                "bm25 + semantic, embedder {}",
                embedder.unwrap_or("unknown")
            );
            if let Some(why) = &failed {
                note.push_str(&format!("; a semantic field failed: {why}"));
            }
            if let Some(pct) = pct {
                note.push_str(&format!(
                    "; vectors {pct}% computed, indices still embedding ranked by bm25 alone"
                ));
            }
            Some(note)
        }
        (false, Some(pct)) => Some(format!(
            "bm25; semantic vectors {pct}% computed, the semantic leg waits for all of them"
        )),
        (false, None) => None,
    }
}

/// The `xerj_search` argument that only a JSON response can carry:
/// `_source` picks fields of the document, `judge` adds `_p_relevant` to each
/// hit. A text answer prints neither, so with one of them the default is
/// JSON and an explicit text format is refused.
fn json_shaping_args(args: &Value) -> Option<&'static str> {
    if !matches!(args.get("_source"), None | Some(Value::Null)) {
        return Some("_source");
    }
    if !matches!(
        args.get("judge"),
        None | Some(Value::Null) | Some(Value::Bool(false))
    ) {
        return Some("judge");
    }
    None
}

/// The refusal for a JSON-shaping argument beside an explicit text format.
fn text_refuses(arg: &str) -> String {
    format!(
        "`{arg}` shapes a JSON response; pass format \"json\" with it, or drop it for the \
         text answer"
    )
}

/// The `xerj_search` checks that need no node, run before its first request
/// (the mapping read that picks a plain query's answer format): scope,
/// `query`/`query_dsl`, `size`/`from`, `rerank`/`judge`, `format` beside
/// `_source`/`judge`, `full` on a text answer, and `max_tokens`.
fn validate_search_args(args: &Value, plain_search: bool) -> Result<(), String> {
    // A build without a mapping runs every validator the real build runs.
    build_search(args)?;
    hybrid::opt_mode(args)?;
    let shapes_json = json_shaping_args(args);
    let default = if plain_search && shapes_json.is_none() {
        answer::Format::LeanePassage
    } else {
        answer::Format::Json
    };
    if answer::opt_format(args, default)?.is_text() {
        if let Some(arg) = shapes_json {
            return Err(text_refuses(arg));
        }
        answer::opt_full(args)?;
    }
    token_budget::opt_max_tokens(args)?;
    Ok(())
}

/// Whether a `GET /{index}/_mapping` response maps a file path (`ax_path`,
/// or `path` on a reference corpus) in any of its indices: then its documents
/// are files a `path:line` answer can cite. A target with none of them is
/// records (`products`), and its plain-query answer stays the JSON document.
/// A response that names no index is treated as files: its answer is the
/// no-match text. One autoindex prefix mixes both (`tv-docs` beside a
/// `tv-benches-*` data index), so one index with paths is enough.
fn mapping_holds_files(mapping: &Value) -> bool {
    let Some(indices) = mapping.as_object() else {
        return true;
    };
    indices.is_empty()
        || indices.values().any(|index| {
            ["ax_path", "path"].iter().any(|field| {
                index
                    .pointer(&format!("/mappings/properties/{field}"))
                    .is_some()
            })
        })
}

#[cfg(test)]
mod ranked_note_tests {
    use super::*;

    #[test]
    fn the_count_line_names_what_ranked_and_never_a_failed_leg() {
        assert_eq!(ranked_note(false, Some("lexical"), None, None), None);
        assert_eq!(
            ranked_note(
                true,
                Some("neural"),
                None,
                Some(&json!({"semantic_hits": 12}))
            ),
            Some("bm25 + semantic, embedder neural".into())
        );
        let failed = json!({"semantic_hits": 0, "semantic_failed": ["body: HTTP 500"]});
        assert_eq!(
            ranked_note(true, Some("neural"), None, Some(&failed)),
            Some("bm25; the semantic leg failed: body: HTTP 500".into())
        );
        let partial = json!({"semantic_hits": 3, "semantic_failed": ["code: timeout"]});
        let note = ranked_note(true, Some("neural"), None, Some(&partial)).unwrap();
        assert!(
            note.starts_with("bm25 + semantic") && note.contains("code: timeout"),
            "{note}"
        );
        let vectors = json!({"coverage_pct": 41.5});
        let note = ranked_note(false, Some("neural"), Some(&vectors), None).unwrap();
        assert!(
            note.starts_with("bm25;") && note.contains("41.5%"),
            "{note}"
        );
    }
}

#[cfg(test)]
mod answer_shape_tests {
    use super::*;

    #[test]
    fn records_answer_in_json_and_files_in_text() {
        let files =
            json!({"ax-docs": {"mappings": {"properties": {"ax_path": {"type": "keyword"}}}}});
        let corpus =
            json!({"tokio-code": {"mappings": {"properties": {"path": {"type": "keyword"}}}}});
        let records =
            json!({"products": {"mappings": {"properties": {"price": {"type": "long"}}}}});
        let mixed = json!({
            "tv-docs": files["ax-docs"].clone(),
            "tv-benches-hdfs": records["products"].clone()
        });
        assert!(mapping_holds_files(&files));
        assert!(mapping_holds_files(&corpus));
        assert!(mapping_holds_files(&mixed));
        assert!(mapping_holds_files(&json!({})));
        assert!(!mapping_holds_files(&records));
    }

    #[test]
    fn a_record_index_gets_its_whole_document() {
        let args = json!({"index": "products", "query": "red shoes"});
        let records = json!({"products": {"mappings": {"properties": {
            "name": {"type": "text"}, "price": {"type": "long"}}}}});
        let (_, _, body) = build_search_with_mapping(&args, Some(&records)).unwrap();
        let body = body.unwrap();
        assert!(body.get("_source").is_none(), "{body}");
        assert_eq!(body["fields"], json!(["_passage"]), "{body}");
        let files = json!({"ax-docs": {"mappings": {"properties": {
            "ax_path": {"type": "keyword"}, "code": {"type": "text"}}}}});
        let (_, _, body) = build_search_with_mapping(&args, Some(&files)).unwrap();
        let body = body.unwrap();
        assert!(
            body["_source"]
                .as_array()
                .is_some_and(|f| f.contains(&json!("ax_path"))),
            "{body}"
        );
        // The caller's own filter wins either way.
        let picked = json!({"index": "products", "query": "red", "_source": ["price"]});
        let (_, _, body) = build_search_with_mapping(&picked, Some(&records)).unwrap();
        assert_eq!(body.unwrap()["_source"], json!(["price"]));
    }

    #[test]
    fn source_and_judge_need_json() {
        assert_eq!(json_shaping_args(&json!({"query": "x"})), None);
        assert_eq!(json_shaping_args(&json!({"_source": null})), None);
        assert_eq!(json_shaping_args(&json!({"judge": false})), None);
        assert_eq!(
            json_shaping_args(&json!({"_source": ["price"]})),
            Some("_source")
        );
        assert_eq!(
            json_shaping_args(&json!({"_source": false})),
            Some("_source")
        );
        assert_eq!(json_shaping_args(&json!({"judge": true})), Some("judge"));
        assert_eq!(
            json_shaping_args(&json!({"judge": {"mode": "lexical"}})),
            Some("judge")
        );
    }
}

/// Turn a successful JSON search result into the text answer. An error, or
/// a body that is not a JSON object, is returned as it is.
async fn search_text_answer(
    ctx: &Ctx,
    args: &Value,
    result: Value,
    request: answer::AnswerRequest<'_>,
) -> Value {
    if result.get("isError") == Some(&Value::Bool(true)) {
        return result;
    }
    let Some(mut resp) = result
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .filter(Value::is_object)
    else {
        return result;
    };
    answer::apply_rare_identifier_abstention(&mut resp, request.query);
    let roots = answer_folder_roots(ctx, args, &resp).await;
    let request = answer::AnswerRequest {
        roots: &roots,
        ..request
    };
    let rendered = answer::render(&resp, &request);
    let mut out = tool_text(rendered.clone(), false);
    if args.get("evidence").is_some() {
        let root = roots.values().next().map(std::path::PathBuf::from);
        if let Some(receipt) = hub::build_local_evidence_receipt(
            "xerj_search",
            request.pattern,
            request.query,
            &rendered,
            &resp,
            args,
            root.as_deref(),
        ) {
            out["structuredContent"] = json!({ "evidence_receipt": receipt });
        }
    }
    out
}

/// The catalog's index-to-folder map for a text answer, read only when its
/// file hits come from two or more indices: two folders can hold the same
/// relative path, and the answer must say which is which (#2644), as
/// `xerj search` does. Empty when the scope is not one prefix or the catalog
/// cannot be read; the answer then names each file by its index.
pub(crate) async fn answer_folder_roots(
    ctx: &Ctx,
    args: &Value,
    resp: &Value,
) -> std::collections::BTreeMap<String, String> {
    if answer::file_hit_indices(resp).len() < 2 {
        return std::collections::BTreeMap::new();
    }
    let Some(prefix) = xerj_autoindex::search::prefix_from_scope(
        args.get("prefix").and_then(Value::as_str),
        args.get("index").and_then(Value::as_str),
    ) else {
        return std::collections::BTreeMap::new();
    };
    let url = ctx.base_url.clone();
    let key = api_key_from_header(ctx.auth.clone());
    tokio::task::spawn_blocking(move || {
        xerj_autoindex::staleness::fetch_folder_roots(&url, key.as_deref(), &prefix)
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// The search tools whose results carry `_xerj.embed_mode` (#2513).
fn embed_mode_reported(name: &str) -> bool {
    matches!(
        name,
        "xerj_search" | "xerj_semantic_search" | "xerj_hybrid_search"
    )
}

/// The embedder backend of the searched indexes, from `GET
/// /v1/embedding/identity?index=<searched>` (rc.106: an index keeps the
/// embedder it was built with, so the node's default for new indexes is not
/// the answer). Without an index, the node's. A refused key, an old node, a
/// malformed body or a search over indexes with no `semantic_text` field is
/// `None`, and the response then says nothing about the embedder instead of
/// guessing.
async fn node_embed_mode(ctx: &Ctx, searched: Option<&str>) -> Option<String> {
    use xerj_autoindex::search::{
        embed_identity_path_for, embed_mode_from_identity, EMBED_IDENTITY_PATH,
    };
    let path = match searched {
        Some(index) => embed_identity_path_for(index),
        None => EMBED_IDENTITY_PATH.to_string(),
    };
    let (code, text) = status::get(ctx, &path).await.ok()?;
    if !(200..300).contains(&code) {
        return None;
    }
    embed_mode_from_identity(&serde_json::from_str::<Value>(&text).ok()?)
}

/// The text a search tool's query asks in words: `query` for `xerj_search`
/// (a plain string only) and `xerj_semantic_search`, and the first string
/// `query` inside a hybrid sub-query.
fn query_words(name: &str, args: &Value) -> Option<String> {
    fn first_query(v: &Value) -> Option<&str> {
        match v {
            Value::Object(map) => {
                if let Some(Value::String(q)) = map.get("query") {
                    return Some(q.as_str());
                }
                // `{"match": {"body": "words"}}`: the field's value is the text.
                for key in ["match", "match_phrase"] {
                    if let Some(Value::Object(fields)) = map.get(key) {
                        if let Some(q) = fields.values().find_map(Value::as_str) {
                            return Some(q);
                        }
                    }
                }
                map.values().find_map(first_query)
            }
            Value::Array(items) => items.iter().find_map(first_query),
            _ => None,
        }
    }
    let text = match name {
        "xerj_hybrid_search" => first_query(args.get("queries")?)?,
        _ => args.get("query")?.as_str()?,
    };
    Some(text.to_string()).filter(|t| !t.trim().is_empty())
}

/// Add `_xerj.embed_mode` (and the `lexical_embedder` hint) to a successful
/// JSON search result. Outside the word budget, like the staleness hint.
fn apply_embed_mode(result: Value, mode: Option<&str>, name: &str, args: &Value) -> Value {
    if mode.is_none() || result.get("isError") == Some(&Value::Bool(true)) {
        return result;
    }
    let Some(text) = result.pointer("/content/0/text").and_then(Value::as_str) else {
        return result;
    };
    let Ok(mut resp) = serde_json::from_str::<Value>(text) else {
        return result;
    };
    let query = query_words(name, args);
    xerj_autoindex::search::attach_embed_mode(&mut resp, mode, query.as_deref(), name);
    tool_text(resp.to_string(), false)
}

/// Plain-word `xerj_search` on a code corpus (#2122).
///
/// Same gate as `xerj search` ([`is_code_corpus`]): a readable mapping
/// without `defs` is prose and is left on the engine's order (a data `name`
/// column does not make a Markdown corpus code). An unreadable mapping keeps
/// the code-shaped query, so the demotion applies there too.
/// An explicit `sort`, `rerank`, or `judge` owns the order.
fn plain_search_demotes_test_paths(args: &Value, mapping: Option<&Value>) -> bool {
    let Some(Value::String(q)) = args.get("query") else {
        return false;
    };
    if q.trim().is_empty() {
        return false;
    }
    if ["sort", "rerank", "judge"]
        .iter()
        .any(|key| args.get(*key).is_some_and(|v| !v.is_null()))
    {
        return false;
    }
    let mapped = mapping.and_then(mapped_property_names);
    is_code_corpus(mapped.as_ref())
}

/// Order a plain-word page on a code corpus and trim it to the caller's page.
///
/// A question whose page is mostly code is reordered by
/// [`xerj_common::code_rank::rerank_question_hits`], and `_score` and
/// `hits.max_score` then carry that order. Otherwise test/example/fuzz/bench
/// scores are halved ([`xerj_autoindex::def::penalize_demoted_paths`], the
/// `path_is_demoted` rules `xerj def` uses). A response that is not a search
/// hit list is returned unchanged.
fn apply_search_path_demotion(text: &str, page: usize, query: &str) -> String {
    let Ok(mut resp) = serde_json::from_str::<Value>(text) else {
        return text.to_string();
    };
    let reranked;
    {
        let Some(hits) = resp.pointer_mut("/hits/hits").and_then(Value::as_array_mut) else {
            return text.to_string();
        };
        // A question whose page is mostly code is ordered by `code_rank`, the
        // pass `xerj search` runs; a lookup, or a page of docs or mail,
        // returns `false` there and keeps the two passes below.
        reranked = xerj_common::code_rank::rerank_question_hits(hits, query);
        if !reranked {
            xerj_autoindex::def::penalize_demoted_paths(hits);
            xerj_common::xccode::render::demote_sparse_definition_hits(hits, query);
        }
        hits.truncate(page);
        if reranked {
            xerj_common::code_rank::settle_scores(hits);
        }
    }
    if reranked {
        xerj_common::code_rank::sync_max_score(&mut resp);
    }
    serde_json::to_string(&resp).unwrap_or_else(|_| text.to_string())
}

/// HTTP method of a proxied engine request. The engine's graph surface is not
/// POST-only (ego/overview are GET, unlink is DELETE), so builders carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Get,
    Post,
    Put,
    Delete,
}

/// What every `build_*` function returns: the request to proxy, fully formed
/// (query params already encoded into the path) — pure and unit-testable.
type BuiltRequest = (Method, String, Option<Value>);

// ── Argument helpers ────────────────────────────────────────────────────────

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    match args.get(key) {
        None | Some(Value::Null) => Err(missing_string(key, false)),
        Some(Value::String(s)) if s.is_empty() => Err(missing_string(key, true)),
        Some(Value::String(s)) => Ok(s.as_str()),
        Some(other) => {
            let got = match other {
                Value::Number(_) => "a number",
                Value::Bool(_) => "a boolean",
                Value::Array(_) => "an array",
                Value::Object(_) => "an object",
                _ => "the wrong JSON type",
            };
            Err(format!(
                "`{key}` must be a non-empty string, got {got}. {}",
                string_field_hint(key)
            ))
        }
    }
}

fn missing_string(key: &str, empty: bool) -> String {
    let lead = if empty {
        format!("`{key}` is empty")
    } else {
        format!("missing required string field `{key}`")
    };
    format!("{lead}. {}", string_field_hint(key))
}

/// What to pass next. The old error named the field and stopped, so the
/// following call was a guess.
fn string_field_hint(key: &str) -> &'static str {
    match key {
        "index" => "Pass the index or wildcard, for example {\"index\": \"ax-*\"}.",
        "field" => "Pass the mapped field name, for example {\"field\": \"body\"}.",
        "query" => "Pass the text to search for, for example {\"query\": \"rotate keys\"}.",
        "namespace" => "Pass the memory namespace, for example {\"namespace\": \"agent\"}.",
        "brain" => "Pass the brain name printed by `xerj brain <folder>`.",
        "prompt" => "Pass the question, for example {\"prompt\": \"where is the parser?\"}.",
        "node" => "Pass a document id, for example {\"node\": \"src/lib.rs\"}.",
        "src" | "dst" => "Pass a document id from xerj_brain_ego.",
        "type" => "Pass the edge type, for example {\"type\": \"calls\"}.",
        "edge_id" => "Pass the edge id xerj_brain_ego returned.",
        "corpus" => "Pass a corpus name from `xerj corpus list`.",
        _ => "Pass a non-empty string.",
    }
}

fn code_search_missing(which: &str) -> String {
    format!(
        "xerj_code_search: missing required string field `{which}`. {}",
        string_field_hint(which)
    )
}

/// `_source` from `args` onto a JSON-object `body`, when the caller set one.
fn copy_source_filter(args: &Value, body: &mut Value) {
    if let (Some(src), Some(obj)) = (
        args.get("_source").filter(|v| !v.is_null()),
        body.as_object_mut(),
    ) {
        obj.insert("_source".into(), src.clone());
    }
}

/// Append `{code, reason}` to the response's `_xerj.hints`, once per code.
/// A response that is not a JSON object is left alone.
pub(crate) fn push_hint(resp: &mut Value, code: &str, reason: &str) {
    let Some(obj) = resp.as_object_mut() else {
        return;
    };
    let xerj = obj.entry("_xerj").or_insert_with(|| json!({}));
    let Some(xerj) = xerj.as_object_mut() else {
        return;
    };
    let hints = xerj.entry("hints").or_insert_with(|| json!([]));
    let Some(hints) = hints.as_array_mut() else {
        return;
    };
    if hints
        .iter()
        .any(|h| h.get("code").and_then(Value::as_str) == Some(code))
    {
        return;
    }
    hints.push(json!({ "code": code, "reason": reason }));
}

/// `_xerj.hints` code when a JSON string `query` was read as DSL (#3272).
const DSL_STRING_HINT: &str = "query_string_parsed_as_dsl";

/// #3272: some MCP clients send a DSL object as a JSON-encoded string
/// (`"{\"match_all\":{}}"`). Read on the plain-word path, that string matched
/// nothing (0 hits where `curl` found 4,735). A string whose trimmed text is
/// a JSON object is DSL. A whole search body (`{"query": {...}, "size": 5}`)
/// gives its clause, and its `size` / `from` / `sort` / `_source` when the
/// call did not set them. Anything else stays plain text. Returns whether
/// the string was read as DSL.
pub(crate) fn read_dsl_string(args: &mut Value) -> bool {
    let mut changed = false;
    for key in ["query", "query_dsl"] {
        let Some(Value::String(text)) = args.get(key) else {
            continue;
        };
        let trimmed = text.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(Value::Object(mut clause)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(Value::Object(inner)) = clause.get("query").cloned() {
            for extra in ["size", "from", "sort", "_source"] {
                if let Some(v) = clause.get(extra) {
                    if args.get(extra).is_none_or(Value::is_null) {
                        args[extra] = v.clone();
                    }
                }
            }
            clause = inner;
        }
        if clause.is_empty() {
            continue;
        }
        args[key] = Value::Object(clause);
        changed = true;
    }
    changed
}

/// Copy an optional field from `args` into `body` under the same key, if present.
fn copy_opt(args: &Value, body: &mut serde_json::Map<String, Value>, key: &str) {
    if let Some(v) = args.get(key) {
        if !v.is_null() {
            body.insert(key.to_string(), v.clone());
        }
    }
}

/// Optional non-negative integer. Absent is fine. Present-but-mistyped is an
/// error that names the field: copying a string `"size"` through produced
/// `invalid type: string "", expected usize at line 1 column 21`, which does
/// not say which argument to fix or what to send instead.
fn opt_u64(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_u64().map(Some).ok_or_else(|| integer_arg_error(key)),
        Some(_) => Err(integer_arg_error(key)),
    }
}

fn integer_arg_error(key: &str) -> String {
    format!("`{key}` must be a non-negative integer, for example {{\"{key}\": 10}}")
}

/// Percent-encode one path segment or query value (RFC 3986 unreserved set
/// passes through; everything else, including `/`, is `%XX`-encoded). Node
/// ids are arbitrary document ids, so this is not optional.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Join `(key, value)` pairs into a query string, percent-encoding values
/// (keys are fixed identifiers). Empty input → empty string (no `?`).
fn qs(pairs: &[(&str, String)]) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    let joined: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{k}={}", enc(v)))
        .collect();
    format!("?{}", joined.join("&"))
}

/// Read an optional bi-temporal instant argument: an epoch-ms number or an
/// RFC3339 string, stringified for the query line (the engine parses both).
fn opt_instant(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(format!(
            "`{key}` must be an epoch-ms number or an RFC3339 string"
        )),
    }
}

/// Read an optional argument of one exact JSON type. Present-but-mistyped is a
/// builder error, never a silent drop: an agent that sends
/// `include_expired: "true"` must be told, not handed the default and left
/// believing it saw history. (Same policy `opt_instant` already applies.)
fn opt_typed<'a, T>(
    args: &'a Value,
    key: &str,
    want: &str,
    read: impl Fn(&'a Value) -> Option<T>,
) -> Result<Option<T>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => read(v)
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be {want}")),
    }
}

// ── Per-tool request builders → (method, path, body) ────────────────────────

/// Normalise the optional `rerank` argument into the `_search` body.
///
/// `plain_query` is the tool's `query` when the caller passed a plain string.
/// It matters because the string path expands into the definition-first `bool`
/// shape, and the node refuses to read a question out of a `bool` tree — so
/// without this every plain-string search that asked for reranking would come
/// back 400. The caller's words ARE the question; they are carried across.
///
/// Refusals here mirror the node's, using the node's own validator
/// ([`xerj_rerank::RerankConfig::from_json`]), so an agent is told about a
/// misspelt key without paying for a round trip. Present-but-mistyped is an
/// error, never a silent drop (the `opt_typed` policy): an agent that asked for
/// reranking and silently did not get it would trust an order nobody judged.
fn apply_rerank(
    args: &Value,
    body: &mut serde_json::Map<String, Value>,
    plain_query: Option<&str>,
    query_required: bool,
) -> Result<(), String> {
    let mut block = match args.get("rerank") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(()),
        Some(Value::Bool(true)) => serde_json::Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(_) => {
            return Err(
                "`rerank` must be true, or an object such as {\"min_score\": 0.5} \
                 (pass {} for defaults)"
                    .to_string(),
            )
        }
    };
    if body.contains_key("sort") {
        return Err(
            "`rerank` cannot be combined with `sort`: an explicit sort already fixes the \
             order, and reranking would discard it. Drop one of them"
                .to_string(),
        );
    }
    if !block.contains_key("query") {
        match plain_query {
            Some(q) => {
                block.insert("query".into(), json!(q));
            }
            None if query_required => {
                return Err(
                    "`rerank.query` is required for a hybrid search: it fuses several \
                     sub-queries, so there is no single question to judge documents \
                     against. Pass the natural-language question, e.g. \
                     {\"rerank\": {\"query\": \"why did the vpn drop?\"}}"
                        .to_string(),
                )
            }
            // A DSL object: the node reads the question from `match`,
            // `match_phrase`, `multi_match`, `semantic` and `simple_query_string`,
            // and refuses by name for anything else. Left to it, so there is
            // one implementation of that rule.
            None => {}
        }
    }
    let block = Value::Object(block);
    xerj_rerank::RerankConfig::from_json(&block).map_err(|e| e.to_string())?;
    body.insert("rerank".into(), block);
    Ok(())
}

/// Normalise the optional `judge` argument into the `_search` body (issue
/// #1060) — the local, zero-token counterpart of [`apply_rerank`].
///
/// Same shape, same `opt_typed` policy, same plain-question carry: the string
/// path expands into a `bool` tree the node refuses to read a question from,
/// so the caller's words are carried into `judge.query` or every plain-string
/// judged search would be a 400. Refusals mirror the node's, using the node's
/// own validator ([`xerj_rerank::judge::JudgeConfig::from_json`]), so an agent
/// is told about a misspelt key without a round trip.
fn apply_judge(
    args: &Value,
    body: &mut serde_json::Map<String, Value>,
    plain_query: Option<&str>,
    query_required: bool,
) -> Result<(), String> {
    let mut block = match args.get("judge") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => return Ok(()),
        Some(Value::Bool(true)) => serde_json::Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(_) => {
            return Err(
                "`judge` must be true, or an object such as {\"min_p\": 0.5} \
                 (pass {} for defaults)"
                    .to_string(),
            )
        }
    };
    if body.contains_key("sort") {
        return Err(
            "`judge` cannot be combined with `sort`: an explicit sort already fixes the \
             order, and judging would reorder around it. Drop one of them"
                .to_string(),
        );
    }
    if !block.contains_key("query") {
        match plain_query {
            Some(q) => {
                block.insert("query".into(), json!(q));
            }
            None if query_required => {
                return Err(
                    "`judge.query` is required for a hybrid search: it fuses several \
                     sub-queries, so there is no single question to judge documents \
                     against. Pass the natural-language question, e.g. \
                     {\"judge\": {\"query\": \"why did the vpn drop?\"}}"
                        .to_string(),
                )
            }
            // A DSL object: the node reads the question from `match`,
            // `match_phrase`, `multi_match`, `semantic` and
            // `simple_query_string`, and refuses by name for anything else.
            // Left to it, so there is one implementation of that rule.
            None => {}
        }
    }
    let block = Value::Object(block);
    xerj_rerank::judge::JudgeConfig::from_json(&block).map_err(|e| e.to_string())?;
    body.insert("judge".into(), block);
    Ok(())
}

fn build_search(args: &Value) -> Result<BuiltRequest, String> {
    build_search_with_mapping(args, None)
}

/// One scope for both mapping discovery and search.
///
/// `prefix` is [`xerj_autoindex::search::resolve_prefix`], the function
/// `xerj search --prefix` uses. Omitting both (or passing `null`) uses the
/// CLI default prefix (`ax`), which is what `xerj search` does when
/// `--prefix` is omitted (#962). A present `index` or `prefix` that is not a
/// non-empty string is an error, never the default: `index: ""`, `5`, `true`
/// or `["docs"]` used to search `ax-*` silently and answer from the wrong
/// corpus. Both is an error: the two scopes name different things and
/// neither is a safe default.
fn search_index(args: &Value) -> Result<String, String> {
    let index = match args.get("index") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        Some(_) => return Err("`index` must be a non-empty string, for example {\"index\": \"docs\"}; omit it to search ax-*".into()),
    };
    let prefix = match args.get("prefix") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        Some(_) => return Err("`prefix` must be a non-empty string, for example {\"prefix\": \"project\"} searches project-*".into()),
    };
    match (index, prefix) {
        (Some(_), Some(_)) => Err(
            "pass either `index` or `prefix`, not both; `prefix`: \"project\" searches project-*"
                .into(),
        ),
        (Some(index), None) => Ok(index.to_owned()),
        (None, Some(prefix)) => xerj_autoindex::search::resolve_prefix(prefix)
            .map(|resolved| resolved.pattern)
            .map_err(|e| format!("`prefix` {e}")),
        (None, None) => {
            xerj_autoindex::search::resolve_prefix(xerj_autoindex::search::DEFAULT_SEARCH_PREFIX)
                .map(|resolved| resolved.pattern)
                .map_err(|e| format!("`prefix` {e}"))
        }
    }
}

/// Resolve the new query fields before any mapping request while accepting
/// legacy object-valued `query` and omitted-query browsing.
fn search_query(args: &Value) -> Result<Option<&Value>, String> {
    let dsl = match args.get("query_dsl") {
        None | Some(Value::Null) => None,
        Some(v @ Value::Object(_)) => Some(v),
        Some(_) => return Err(
            "`query_dsl` must be a JSON object, for example {\"query_dsl\": {\"match_all\": {}}}"
                .into(),
        ),
    };
    let query = args.get("query").filter(|v| !v.is_null());
    if dsl.is_some() && query.is_some() {
        return Err(
            "pass either `query` (plain words) or `query_dsl` (an ES query-DSL clause), not both"
                .into(),
        );
    }
    match dsl.or(query) {
        None => Ok(None),
        Some(v @ Value::Object(_)) => Ok(Some(v)),
        Some(v @ Value::String(q)) if !q.trim().is_empty() => Ok(Some(v)),
        Some(_) => Err("`query` must be non-empty plain search text; use `query_dsl` for a structured ES query-DSL clause, for example {\"query_dsl\": {\"match_all\": {}}}".into()),
    }
}

/// [`build_search`] with the target's `GET /{index}/_mapping` body (#1961).
///
/// A plain-string query is shaped by `xerj_common::code_query` — the same
/// implementation `xerj search` uses (#1601/#1602). On a corpus that maps none
/// of `name`/`code`/`defs` the code legs are dropped and the prose fields are
/// searched, instead of the request 400ing on a field the index does not map.
/// `None` (no readable mapping) keeps the historical #916 shape.
fn build_search_with_mapping(
    args: &Value,
    mapping: Option<&Value>,
) -> Result<BuiltRequest, String> {
    let index = search_index(args)?;
    let mut body = serde_json::Map::new();
    let mut plain_string = false;
    match search_query(args)? {
        Some(Value::String(q)) if !q.trim().is_empty() => {
            plain_string = true;
            // The same mapping-aware, definition-first shape as `xerj search`.
            let mapped = mapping.and_then(mapped_property_names);
            let numeric = mapping.map(numeric_property_names);
            // A dataset autoindex marked as mostly code shapes a plain-words
            // question, and an identifier lookup, for code as `xerj search`
            // does.
            let built = xerj_common::code_query::search_query_body_for_code_mapping(
                q,
                10,
                mapped.as_ref(),
                numeric.as_ref(),
                mapping,
            );
            body.insert("query".into(), built["query"].clone());
        }
        Some(q @ Value::Object(_)) => {
            body.insert("query".into(), q.clone());
        }
        None => {
            body.insert("query".into(), json!({ "match_all": {} }));
        }
        Some(_) => return Err("`query` must be non-empty plain search text; use `query_dsl` for a structured ES query-DSL clause, for example {\"query_dsl\": {\"match_all\": {}}}".into()),
    }
    if let Some(n) = opt_u64(args, "size")? {
        body.insert("size".into(), json!(n));
    }
    if let Some(n) = opt_u64(args, "from")? {
        body.insert("from".into(), json!(n));
    }
    for k in ["sort", "_source"] {
        copy_opt(args, &mut body, k);
    }
    let plain_query = match args.get("query") {
        Some(Value::String(q)) if plain_string => Some(q.as_str()),
        _ => None,
    };
    apply_rerank(args, &mut body, plain_query, false)?;
    apply_judge(args, &mut body, plain_query, false)?;
    // String-mode defaults, only where the caller left them unset: project
    // `_source` down to the citation fields and ask for `_passage` so the
    // response is the matching snippet, not the whole file body (measured ~9x
    // smaller for 3 code hits). An index of records (no file path in its
    // mapping) keeps the whole document: there the fields are the answer.
    let records = mapping.is_some_and(|m| !mapping_holds_files(m));
    if plain_string && !records {
        body.entry("_source".to_string()).or_insert_with(|| {
            json!([
                "ax_path",
                // Every name of a deduplicated file, so the hit cites the
                // live one rather than a backup copy (#2402).
                "ax_paths",
                "ax_file",
                "ax_locator",
                "path",
                "line",
                "start_line",
                "language",
                "kind",
                "code",
                "title"
            ])
        });
    }
    if plain_string {
        body.entry("fields".to_string())
            .or_insert_with(|| json!(["_passage"]));
    }
    Ok((
        Method::Post,
        format!("/{index}/_search"),
        Some(Value::Object(body)),
    ))
}

fn build_semantic(args: &Value) -> Result<BuiltRequest, String> {
    let index = req_str(args, "index")?;
    let field = req_str(args, "field")?;
    let query = req_str(args, "query")?;
    let k = opt_u64(args, "k")?.unwrap_or(10);

    let mut semantic = json!({ "field": field, "query": query, "k": k });
    if let Some(f) = args.get("filter") {
        if !f.is_null() {
            semantic["filter"] = f.clone();
        }
    }
    // Also cap `size` at k so the response isn't padded past the requested set.
    let mut body = json!({ "query": { "semantic": semantic }, "size": k });
    copy_source_filter(args, &mut body);
    Ok((Method::Post, format!("/{index}/_search"), Some(body)))
}

fn build_vector(args: &Value) -> Result<BuiltRequest, String> {
    let index = req_str(args, "index")?;
    let field = req_str(args, "field")?;
    let vector = args
        .get("query_vector")
        .filter(|v| v.is_array())
        .ok_or_else(|| "missing required array field `query_vector`".to_string())?;
    let k = opt_u64(args, "k")?.unwrap_or(10);

    let mut knn = serde_json::Map::new();
    knn.insert("field".into(), json!(field));
    knn.insert("query_vector".into(), vector.clone());
    knn.insert("k".into(), json!(k));
    if let Some(nc) = opt_u64(args, "num_candidates")? {
        knn.insert("num_candidates".into(), json!(nc));
    }
    if let Some(f) = args.get("filter") {
        if !f.is_null() {
            knn.insert("filter".into(), f.clone());
        }
    }
    let mut body = json!({ "knn": Value::Object(knn), "size": k });
    copy_source_filter(args, &mut body);
    Ok((Method::Post, format!("/{index}/_search"), Some(body)))
}

fn build_hybrid(args: &Value) -> Result<BuiltRequest, String> {
    let index = req_str(args, "index")?;
    let queries = args
        .get("queries")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| "missing or empty required array field `queries`".to_string())?;

    let mut hybrid = serde_json::Map::new();
    hybrid.insert("queries".into(), Value::Array(queries.clone()));
    if let Some(f) = args.get("fusion") {
        if !f.is_null() {
            hybrid.insert("fusion".into(), f.clone());
        }
    }
    let mut body = serde_json::Map::new();
    body.insert("query".into(), json!({ "hybrid": Value::Object(hybrid) }));
    if let Some(n) = opt_u64(args, "size")? {
        body.insert("size".into(), json!(n));
    }
    // #3272: `_source` was dropped here, so a hybrid search that named only
    // prose fields still returned every stored field, vectors included.
    copy_opt(args, &mut body, "_source");
    apply_rerank(args, &mut body, None, true)?;
    apply_judge(args, &mut body, None, true)?;
    Ok((
        Method::Post,
        format!("/{index}/_search"),
        Some(Value::Object(body)),
    ))
}

fn build_memory_store(args: &Value) -> Result<BuiltRequest, String> {
    let namespace = req_str(args, "namespace")?;
    // `text` is required unless a raw `vector` is supplied; the engine enforces
    // "non-empty text or a vector", so mirror that leniently here.
    let has_text = args
        .get("text")
        .and_then(Value::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let has_vector = args.get("vector").map(Value::is_array).unwrap_or(false);
    if !has_text && !has_vector {
        return Err("a memory must have non-empty `text` or a `vector`".to_string());
    }

    let mut body = serde_json::Map::new();
    for k in [
        "text",
        "metadata",
        "id",
        "vector",
        "dedup",
        "dedup_threshold",
    ] {
        copy_opt(args, &mut body, k);
    }
    Ok((
        Method::Post,
        format!("/_memory/{namespace}"),
        Some(Value::Object(body)),
    ))
}

fn build_memory_recall(args: &Value) -> Result<BuiltRequest, String> {
    let namespace = req_str(args, "namespace")?;
    let mut body = serde_json::Map::new();
    for k in [
        "query",
        "vector",
        "semantic",
        "hybrid",
        "fusion",
        "k",
        "filter",
        "recency_weight",
        "graph",
    ] {
        copy_opt(args, &mut body, k);
    }
    Ok((
        Method::Post,
        format!("/_memory/{namespace}/_recall"),
        Some(Value::Object(body)),
    ))
}

// ── xerj_plan: prompt in, validated DSL out (#1056) ─────────────────────────

/// `xerj_plan` → `POST /_ask`. The planner itself lives in the engine
/// (`xerj-api::ask_api`); this proxy only carries the two arguments. `index`
/// defaults to the autoindex prefix exactly like `xerj_search` (#962): after
/// `xerj autoindex` the common call is `xerj_plan(prompt=…)` and it just works.
fn build_plan(args: &Value) -> Result<BuiltRequest, String> {
    // Whitespace-only is refused here rather than shipped to the engine's
    // 400: the caller should hear it from the tool they called.
    let prompt = match args.get("prompt") {
        None | Some(Value::Null) => return Err(missing_string("prompt", false)),
        Some(Value::String(s)) if s.trim().is_empty() => {
            return Err(missing_string("prompt", true));
        }
        Some(Value::String(s)) => s.trim().to_string(),
        Some(_) => {
            return Err(format!(
                "`prompt` must be a non-empty string. {}",
                string_field_hint("prompt")
            ));
        }
    };
    let index = args
        .get("index")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("ax-*")
        .to_string();
    Ok((
        Method::Post,
        "/_ask".to_string(),
        Some(json!({ "index": index, "prompt": prompt })),
    ))
}

// ── Second-brain builders (graph surface: GET/POST/DELETE) ──────────────────

fn build_brain_ego(args: &Value) -> Result<BuiltRequest, String> {
    let brain = req_str(args, "brain")?;
    let node = req_str(args, "node")?;

    let mut q: Vec<(&str, String)> = vec![("node", node.to_string())];
    if let Some(h) = opt_typed(args, "hops", "an integer (1 or 2)", Value::as_u64)? {
        q.push(("hops", h.to_string()));
    }
    if let Some(d) = opt_typed(args, "direction", "a string (out|in|both)", Value::as_str)? {
        q.push(("direction", d.to_string()));
    }
    // The HTTP surface takes a comma-separated list; the schema takes an
    // array (better for models). Join here.
    if let Some(types) = opt_typed(args, "types", "an array of strings", |v| {
        v.as_array()
            .and_then(|a| a.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
    })? {
        if !types.is_empty() {
            q.push(("types", types.join(",")));
        }
    }
    if let Some(l) = opt_typed(args, "limit", "an integer", Value::as_u64)? {
        q.push(("limit", l.to_string()));
    }
    if let Some(a) = opt_instant(args, "as_of")? {
        q.push(("as_of", a));
    }
    if let Some(b) = opt_typed(args, "include_expired", "a boolean", Value::as_bool)? {
        q.push(("include_expired", b.to_string()));
    }
    // Deliberate default flip vs the HTTP surface: agents nearly always want
    // node previews, so the proxy sets include_nodes explicitly, default true.
    let include_nodes =
        opt_typed(args, "include_nodes", "a boolean", Value::as_bool)?.unwrap_or(true);
    q.push(("include_nodes", include_nodes.to_string()));

    Ok((
        Method::Get,
        format!("/_graph/{}/ego{}", enc(brain), qs(&q)),
        None,
    ))
}

fn build_brain_link(args: &Value) -> Result<BuiltRequest, String> {
    let brain = req_str(args, "brain")?;
    let src = req_str(args, "src")?;
    let dst = req_str(args, "dst")?;
    let edge_type = req_str(args, "type")?;

    let mut body = serde_json::Map::new();
    body.insert("src".into(), json!(src));
    body.insert("dst".into(), json!(dst));
    body.insert("type".into(), json!(edge_type));
    for k in ["evidence", "weight", "confidence", "valid_at"] {
        copy_opt(args, &mut body, k);
    }
    Ok((
        Method::Post,
        format!("/_graph/{}/link", enc(brain)),
        Some(Value::Object(body)),
    ))
}

fn build_brain_unlink(args: &Value) -> Result<BuiltRequest, String> {
    let brain = req_str(args, "brain")?;
    let edge_id = req_str(args, "edge_id")?;
    let mut q: Vec<(&str, String)> = Vec::new();
    if let Some(at) = opt_instant(args, "invalid_at")? {
        q.push(("invalid_at", at));
    }
    Ok((
        Method::Delete,
        format!("/_graph/{}/link/{}{}", enc(brain), enc(edge_id), qs(&q)),
        None,
    ))
}

/// `xerj_sources`: list / status / connect / delete a live database source.
fn build_sources(args: &Value) -> Result<BuiltRequest, String> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
    let name = || req_str(args, "name");
    match action {
        "list" => Ok((Method::Get, "/_xerj/sources".into(), None)),
        "status" => Ok((
            Method::Get,
            format!("/_xerj/sources/{}", enc(name()?)),
            None,
        )),
        "delete" => {
            let q = if args.get("delete_indices").and_then(Value::as_bool) == Some(true) {
                "?delete_indices=true"
            } else {
                ""
            };
            Ok((
                Method::Delete,
                format!("/_xerj/sources/{}{q}", enc(name()?)),
                None,
            ))
        }
        "connect" => {
            let n = name()?;
            req_str(args, "url")?;
            let mut body = serde_json::Map::new();
            for k in [
                "url",
                "password_env",
                "password_file",
                "tables",
                "exclude_tables",
                "mode",
                "watermark_column",
                "publication",
                "index_prefix",
                "facts_namespace",
            ] {
                if let Some(v) = args.get(k) {
                    body.insert(k.into(), v.clone());
                }
            }
            Ok((
                Method::Put,
                format!("/_xerj/sources/{}", enc(n)),
                Some(Value::Object(body)),
            ))
        }
        other => Err(format!(
            "`action` must be list, status, connect or delete (got {other:?})"
        )),
    }
}

fn build_brain_overview(args: &Value) -> Result<BuiltRequest, String> {
    let brain = req_str(args, "brain")?;
    let mut q: Vec<(&str, String)> = Vec::new();
    if let Some(a) = opt_instant(args, "as_of")? {
        q.push(("as_of", a));
    }
    if let Some(t) = opt_typed(args, "top", "an integer", Value::as_u64)? {
        q.push(("top", t.to_string()));
    }
    Ok((
        Method::Get,
        format!("/_graph/{}/overview{}", enc(brain), qs(&q)),
        None,
    ))
}

// ── xerj_code_search: the shared reference-coding pipeline ──────────────────

/// Synchronous [`XcHttp`] over a fresh reqwest client. This crate is
/// deliberately async-only (no `blocking` feature), so each call runs on a
/// private current-thread runtime inside the `spawn_blocking` below — no
/// query logic lives here, only transport.
struct McpXc {
    base_url: String,
    auth: Option<String>,
    /// `Ctx.client`'s deadline does not reach this fresh client; without one a
    /// node that accepts and never answers holds the tool call (and the stdio
    /// loop behind it) forever.
    timeout: Duration,
}

impl McpXc {
    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        let url = format!("{}{}", self.base_url, path);
        let base_url = self.base_url.clone();
        let auth = self.auth.clone();
        let timeout = self.timeout;
        let method = method.to_string();
        let body = body.cloned();
        rt.block_on(async move {
            let client = node_http_builder(&base_url)
                .timeout(timeout)
                .build()
                .map_err(|e| format!("http client: {e}"))?;
            let m = reqwest::Method::from_bytes(method.as_bytes())
                .map_err(|_| format!("not an HTTP method: {method}"))?;
            let mut req = client.request(m, &url);
            if let Some(h) = auth.as_deref() {
                req = req.header("Authorization", h);
            }
            if let Some(b) = &body {
                req = req.json(b);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| mcp_xc_send_error(&base_url, &url, &e))?;
            // Surface the status WITH the body: the tri-state callers (404 =
            // zero, not error) classify it themselves.
            let status = resp.status().as_u16();
            let text = resp.text().await.map_err(|e| format!("read {url}: {e}"))?;
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::String(text));
            match status {
                200..=299 => Ok(v),
                404 => Err("__404__".to_string()),
                other => Err(proxy_status_failure(&base_url, &url, other, &v.to_string())
                    .unwrap_or_else(|| format!("HTTP {other}: {v}"))),
            }
        })
    }
}

impl xerj_common::xccode::XcHttp for McpXc {
    fn get_mapping(&self, path: &str) -> Result<Value, String> {
        self.request("GET", path, None)
    }
    fn cat_indices_json(&self, pattern: &str) -> Result<Vec<String>, String> {
        let v = match self.request(
            "GET",
            &format!("/_cat/indices/{pattern}?format=json&h=index"),
            None,
        ) {
            Ok(v) => v,
            // A 404 on a wildcard means "no such indices" -> none, not an error.
            Err(e) if e.contains("__404__") => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        v.as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| r.get("index").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .ok_or_else(|| "non-array _cat reply".to_string())
    }
    fn search(&self, index: &str, body: &Value) -> Result<Value, String> {
        self.request("POST", &format!("/{index}/_search"), Some(body))
    }
}

/// `xerj_index_budget` — the autoindex preflight, without indexing.
///
/// The walk and the plan math are `xerj_autoindex::budget`. Disk numbers come
/// from the same allocation probe autoindex uses. A node that is down still
/// returns the file counts; the disk field is then null.
async fn run_index_budget(ctx: &Ctx, args: &Value) -> Value {
    let path = match args.get("path").and_then(Value::as_str) {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => return tool_text("xerj_index_budget: `path` is required", true),
    };
    let prefix = args
        .get("prefix")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("ax")
        .to_string();
    let no_semantic = match args.get("no_semantic") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => return tool_text("xerj_index_budget: `no_semantic` must be a boolean", true),
    };
    let max_index_bytes = match args.get("max_index_bytes") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(n) if n > 0 => Some(n),
            _ => {
                return tool_text(
                    "xerj_index_budget: `max_index_bytes` must be a positive integer",
                    true,
                )
            }
        },
        Some(_) => {
            return tool_text(
                "xerj_index_budget: `max_index_bytes` must be a positive integer",
                true,
            )
        }
    };
    let url = ctx.base_url.clone();
    let auth = ctx.auth.clone();
    let joined = tokio::task::spawn_blocking(move || {
        xerj_autoindex::budget::assess_path(
            std::path::Path::new(&path),
            &url,
            auth.as_deref(),
            &prefix,
            max_index_bytes,
            no_semantic,
        )
    })
    .await;
    match joined {
        Ok(Ok(body)) => tool_text(
            serde_json::to_string_pretty(&body).unwrap_or_else(|_| body.to_string()),
            false,
        ),
        Ok(Err(err)) => tool_text(format!("xerj_index_budget: {err:#}"), true),
        Err(err) => tool_text(format!("xerj_index_budget: {err}"), true),
    }
}

/// `Es` stores the bare token and writes `Authorization: ApiKey <token>`.
/// `Ctx.auth` is already that header value.
fn api_key_from_header(auth: Option<String>) -> Option<String> {
    let raw = auth?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let key = trimmed
        .strip_prefix("ApiKey ")
        .or_else(|| trimmed.strip_prefix("ApiKey"))
        .unwrap_or(trimmed)
        .trim();
    if key.is_empty() {
        None
    } else {
        Some(key.to_string())
    }
}

/// `xerj_autoindex_remove` — the same operation as `xerj autoindex remove`.
///
/// `confirm` is not optional in spirit: missing or false returns the plan and
/// `isError: true`, so an agent that only looks at the tool result cannot
/// treat a preview as a finished delete. There is no terminal prompt.
async fn run_autoindex_remove(ctx: &Ctx, args: &Value) -> Value {
    let prefix = match args.get("prefix").and_then(Value::as_str) {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => {
            return tool_text(
                "xerj_autoindex_remove: `prefix` is required. The default name ax is shared \
                 across folders; pass the prefix you indexed with.",
                true,
            )
        }
    };
    let root = match args.get("root") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::String(_)) => {
            return tool_text(
                "xerj_autoindex_remove: `root` must be a non-empty path",
                true,
            )
        }
        Some(_) => return tool_text("xerj_autoindex_remove: `root` must be a string", true),
    };
    let confirm = match args.get("confirm") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return tool_text("xerj_autoindex_remove: `confirm` must be a boolean", true),
    };
    let uncataloged = match args.get("uncataloged") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => {
            return tool_text(
                "xerj_autoindex_remove: `uncataloged` must be a boolean",
                true,
            )
        }
    };
    let url = ctx.base_url.clone();
    let api_key = api_key_from_header(ctx.auth.clone());
    let joined = tokio::task::spawn_blocking(move || {
        xerj_autoindex::remove::execute(xerj_autoindex::remove::RemoveRequest {
            ca_cert: None,
            url,
            api_key,
            prefix,
            root,
            yes: confirm,
            prompt: false,
            state_dir: None,
            uncataloged,
        })
    })
    .await;
    match joined {
        Ok(Ok(report)) => {
            let plan = serde_json::to_string_pretty(&report.body)
                .unwrap_or_else(|_| report.body.to_string());
            tool_text(format!("{}\n{plan}", report.summary), report.exit_code != 0)
        }
        Ok(Err(err)) => tool_text(format!("xerj_autoindex_remove: {err:#}"), true),
        Err(err) => tool_text(format!("xerj_autoindex_remove: {err}"), true),
    }
}

/// Characters of a passage `xerj_code_search` prints when `full` is omitted.
const CODE_SEARCH_PASSAGE_CHARS: usize = 600;

/// `xerj_code_search` — the SAME pipeline `xerj code` runs, from the SAME
/// renderer; only the surface differs. Warnings ride the TOP of the tool text
/// (MCP has no stderr channel, so warnings are content), and the exit-code
/// triangle maps onto `isError`: staleness/not-loaded/transport are errors, a
/// no-match is NOT.
async fn run_code_search(ctx: &Ctx, args: &Value) -> Value {
    let corpus = match args.get("corpus").and_then(Value::as_str) {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => return tool_text(code_search_missing("corpus"), true),
    };
    let query = match args.get("query").and_then(Value::as_str) {
        Some(q) if !q.is_empty() => q.to_string(),
        _ => return tool_text(code_search_missing("query"), true),
    };
    // #1058: the budget is enforced on the RENDERED text (this tool's payload
    // is the shared renderer's output, not the engine JSON). Refused here so
    // a mistyped budget never silently means "no budget".
    let budget = match token_budget::opt_max_tokens_or(args, token_budget::DEFAULT_MAX_TOKENS) {
        Ok(b) => Some(b),
        Err(msg) => return tool_text(format!("xerj_code_search: {msg}"), true),
    };
    let mut p = xerj_common::xccode::CodeParams::new(&corpus, &query);
    // 600 characters a passage, as `xerj search` prints: five of the CLI's
    // 800 do not fit the default answer budget.
    p.full = CODE_SEARCH_PASSAGE_CHARS;
    match args.get("format") {
        None | Some(Value::Null) => {}
        Some(Value::String(f)) if f == "text" || f == "compact" => {}
        Some(Value::String(f)) if f == "meatl" => p.meatl = true,
        Some(_) => {
            return tool_text(
                "xerj_code_search: `format` must be \"text\" or \"meatl\"",
                true,
            )
        }
    }
    if let Some(k) = args.get("k") {
        match k.as_u64().filter(|n| (1..=50).contains(n)) {
            Some(n) => p.k = n as usize,
            None => return tool_text("xerj_code_search: `k` must be an integer 1..=50", true),
        }
    }
    if let Some(m) = args.get("mode").and_then(Value::as_str) {
        match xerj_common::xccode::Mode::parse(m) {
            Some(mode) => p.mode = mode,
            None => return tool_text(format!("xerj_code_search: unknown mode '{m}'"), true),
        }
    }
    if let Some(l) = args.get("lang").and_then(Value::as_str) {
        p.lang = Some(l.to_string());
    }
    match args.get("full").and_then(Value::as_u64) {
        Some(n) => p.full = n as usize,
        None => {
            if args.get("full").is_some() {
                return tool_text(
                    "xerj_code_search: `full` must be a non-negative integer",
                    true,
                );
            }
        }
    }
    p.no_symbol = args
        .get("no_symbol")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    p.stale_ok = args
        .get("stale_ok")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    p.strict_licence = matches!(
        args.get("licence_policy").and_then(Value::as_str),
        Some("strict")
    );

    let base_url = ctx.base_url.clone();
    let auth = ctx.auth.clone();
    let res = tokio::task::spawn_blocking(move || {
        let http = McpXc {
            base_url,
            auth,
            timeout: REQUEST_TIMEOUT,
        };
        let root = code_root();
        xerj_common::xccode::run_code_query(&root, &http, &http.base_url, &p, "stale_ok:true")
    })
    .await;

    let out = match res {
        Ok(out) => out,
        Err(e) => return tool_text(format!("xerj_code_search: join error: {e}"), true),
    };
    let mut text = String::new();
    for w in &out.warnings {
        text.push_str(w);
        text.push('\n');
    }
    text.push_str(&out.text);
    // Budget only successful retrievals — errors pass through in full. A
    // no-match is not an error, but its text has no hit blocks, so the text
    // budgeter passes it through unchanged unless it alone exceeds the budget.
    if !out.is_error {
        if let Some(max_tokens) = budget {
            text = token_budget::budget_code_text(&text, max_tokens);
        }
    }
    tool_text(text, out.is_error)
}

/// `~/.xerj-code` unless `XERJ_CODE_HOME` says otherwise — the SAME root the
/// CLI uses, so both surfaces see the same corpora.
fn code_root() -> std::path::PathBuf {
    if let Ok(home) = std::env::var("XERJ_CODE_HOME") {
        if !home.is_empty() {
            return std::path::PathBuf::from(home);
        }
    }
    xerj_common::home::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".xerj-code")
}

// ── Engine transport ─────────────────────────────────────────────────────────

/// `GET /{index}/_settings` for a plain-string `xerj_search` (#3377): does
/// every index behind `index` declare a CJK bigram default analyzer? Any
/// failure answers `false`, and the caller keeps its CJK run phrases.
async fn fetch_cjk_bigrams(ctx: &Ctx, index: &str) -> bool {
    let url = format!("{}/{index}/_settings", ctx.base_url.trim_end_matches('/'));
    let mut req = ctx.client.get(&url);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    let Ok(resp) = req.send().await else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    resp.json::<Value>()
        .await
        .is_ok_and(|settings| xerj_common::code_query::settings_use_cjk_bigrams(&settings))
}

/// `GET /{index}/_mapping` for a plain-string `xerj_search` (#1961).
///
/// `None` when the node cannot answer or the body is not JSON: the caller
/// then keeps the historical code-shaped query, exactly like the CLI does
/// when the mapping read fails (#1601). Read on every plain-string call, not
/// cached: `xerj autoindex` can add a dataset (and a field) between two tool
/// calls, and a stale mapping is the failure this exists to prevent.
async fn fetch_mapping(ctx: &Ctx, index: &str) -> Option<Value> {
    let url = format!("{}/{index}/_mapping", ctx.base_url.trim_end_matches('/'));
    let mut req = ctx.client.get(&url);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

/// HTTP client for the XERJ node at `base_url`.
///
/// A loopback node (`127.0.0.1`, `localhost`, `::1`, and `0.0.0.0` — the
/// same hosts [`xerj_common::localauth::url_is_loopback`] already treats as
/// this machine) is never reached through `HTTP_PROXY`, `HTTPS_PROXY`, or
/// `ALL_PROXY`. reqwest honours those for `127.0.0.1` unless told not to,
/// and a proxy that cannot connect to loopback answers HTTP 503 while the
/// node is healthy (#2379). A non-loopback URL keeps the process proxy
/// settings, including `NO_PROXY`.
pub(crate) fn node_http_builder(base_url: &str) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    if xerj_common::localauth::url_is_loopback(base_url) {
        builder.no_proxy()
    } else {
        builder
    }
}

/// Proxy reqwest will use for `base_url`, with userinfo removed.
///
/// `None` for loopback (the client is built with [`node_http_builder`], which
/// disables proxies) and when `NO_PROXY` excludes the host. This is
/// `hyper_util`'s env matcher, the one reqwest installs — scheme-specific
/// `HTTP_PROXY` / `HTTPS_PROXY` win over `ALL_PROXY`.
fn env_proxy_label(base_url: &str) -> Option<String> {
    if xerj_common::localauth::url_is_loopback(base_url) {
        return None;
    }
    let uri = base_url.parse::<::http::Uri>().ok()?;
    let intercept = hyper_util::client::proxy::matcher::Matcher::from_env().intercept(&uri)?;
    Some(redact_proxy(intercept.uri()))
}

/// `http://proxy:8080`, never `http://user:secret@proxy:8080`.
fn redact_proxy(uri: &::http::Uri) -> String {
    let scheme = uri.scheme_str().unwrap_or("http");
    let Some(authority) = uri.authority() else {
        return uri.to_string();
    };
    let host_port = authority
        .as_str()
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority.as_str());
    format!("{scheme}://{host_port}")
}

/// `Some` when this status arrived through an env proxy and is one a proxy
/// generates when it cannot reach the upstream (502, 503, 504). The text
/// names the proxy. A 401 or 400 stays the node's own sentence.
pub(crate) fn proxy_status_failure(
    base_url: &str,
    request_url: &str,
    status: u16,
    body: &str,
) -> Option<String> {
    if !matches!(status, 502..=504) {
        return None;
    }
    let proxy = env_proxy_label(base_url)?;
    Some(proxy_gateway_message(request_url, &proxy, status, body))
}

fn proxy_gateway_message(request_url: &str, proxy: &str, status: u16, body: &str) -> String {
    format!(
        "request to {request_url} went through proxy {proxy}, which returned HTTP {status}: {body}"
    )
}

/// Tool text for a proxy request that never got an HTTP response.
///
/// A connect failure means nothing accepted a connection at `XERJ_URL`
/// (#2079). The raw client error does not say so, and agents then drop xerj
/// for the session. HTTP statuses never reach here: a 401 is a response and
/// stays `XERJ returned HTTP 401: …`.
///
/// A failure that went through an env proxy names that proxy instead (#2379).
/// Connection refused on the proxy is not "no node is listening".
/// `McpXc` keeps the "no response" wording `xerj_code_search` tests for when
/// the node accepts and then stays silent. A refused connect still goes
/// through [`transport_failure_text`], so a dead proxy is not reported as a
/// dead node.
fn mcp_xc_send_error(base_url: &str, request_url: &str, err: &reqwest::Error) -> String {
    if err.is_timeout() {
        let detail = error_detail(err);
        return match env_proxy_label(base_url) {
            Some(proxy) => format!("no response from {request_url} via proxy {proxy}: {detail}"),
            None => format!("no response from {request_url}: {detail}"),
        };
    }
    transport_failure_text(base_url, request_url, err)
}

pub(crate) fn transport_failure_text(
    base_url: &str,
    request_url: &str,
    err: &reqwest::Error,
) -> String {
    if let Some(proxy) = env_proxy_label(base_url) {
        return format!(
            "request to {request_url} failed via proxy {proxy}: {}",
            error_detail(err)
        );
    }
    if node_unreachable(err) {
        node_not_listening(base_url, &error_detail(err))
    } else {
        format!("request to {request_url} failed: {err}")
    }
}

/// `true` when the failure is "nothing is listening / the host cannot be
/// reached", not a timeout, a TLS failure after connect, or a builder error.
fn node_unreachable(err: &reqwest::Error) -> bool {
    if err.is_connect() {
        return true;
    }
    let mut source = std::error::Error::source(err);
    while let Some(cur) = source {
        if let Some(io) = cur.downcast_ref::<std::io::Error>() {
            return matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::HostUnreachable
                    | std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::AddrNotAvailable
            );
        }
        let text = cur.to_string().to_ascii_lowercase();
        if text.contains("connection refused")
            || text.contains("network is unreachable")
            || text.contains("host is unreachable")
            || text.contains("no route to host")
            || text.contains("failed to lookup address")
            || text.contains("name or service not known")
            || text.contains("nodename nor servname")
        {
            return true;
        }
        source = cur.source();
    }
    false
}

/// The sentence an agent can act on. `err` is the client detail, kept so the
/// refusal is still diagnosable.
fn node_not_listening(base_url: &str, err: &dyn std::fmt::Display) -> String {
    node_not_listening_with(
        base_url,
        err,
        xerj_common::nodedir::unreachable_node_hint(base_url),
    )
}

/// [`node_not_listening`] with the `node.lock` diagnosis supplied (#2455).
/// A node that was running and died reads differently from one that was
/// never started: the hint names its data dir and PID.
fn node_not_listening_with(
    base_url: &str,
    err: &dyn std::fmt::Display,
    hint: Option<String>,
) -> String {
    let base = base_url.trim_end_matches('/');
    match hint {
        Some(hint) => format!(
            "no XERJ node is listening at {base}. xerj mcp does not start a node. {hint} \
             Then retry this tool. ({err})"
        ),
        None => format!(
            "no XERJ node is listening at {base}. xerj mcp does not start a node. \
             Start one with:\n  {START_LOCAL_NODE}\n\
             then retry this tool. ({err})"
        ),
    }
}

/// reqwest's `Display` often stops at "error sending request"; the OS reason
/// (`Connection refused`) is on the source chain.
fn error_detail(err: &reqwest::Error) -> String {
    let mut out = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cur) = source {
        let next = cur.to_string();
        if !out.contains(&next) {
            out.push_str(": ");
            out.push_str(&next);
        }
        source = cur.source();
    }
    out
}

/// `POST /_memory/{namespace}` — not recall, not the bare list.
fn is_memory_store_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/_memory/") else {
        return false;
    };
    !rest.is_empty() && !rest.contains('/')
}

/// #2284: a flood-stage block on `xerj_memory_store` is a nested
/// `cluster_block_exception`. Replace that blob with the plain disk sentence.
/// `None` keeps the HTTP wrapper — this was not the flood-stage block.
async fn memory_flood_tool_text(ctx: &Ctx, body_text: &str) -> Option<String> {
    let body = serde_json::from_str::<Value>(body_text).ok()?;
    // `None` facts: a plain server sentence comes back unchanged, and a raw
    // block becomes the sentence with unknown free space. The raw case is
    // filled in from `/_cat/allocation` below — the same probe autoindex uses.
    let without = xerj_autoindex::flood::explain_memory_flood(&body, None)?;
    if body
        .pointer("/error/reason")
        .and_then(Value::as_str)
        .is_some_and(|reason| reason == without)
    {
        return Some(without);
    }
    let facts = fetch_allocation(ctx)
        .await
        .map(|alloc| xerj_autoindex::flood::disk_facts_from_allocation(&alloc));
    Some(xerj_autoindex::flood::explain_memory_flood(&body, facts.as_ref()).unwrap_or(without))
}

async fn fetch_allocation(ctx: &Ctx) -> Option<Value> {
    let url = format!(
        "{}/_cat/allocation?format=json",
        ctx.base_url.trim_end_matches('/')
    );
    let mut req = ctx.client.get(&url);
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().await.ok()
}

/// The query `xerj_search` should locate inside each passage (#2266).
/// Other tools do not get the annotation: a semantic/vector ordinal is a
/// chunk index, and `xerj_def` already returns the declaration's `line`.
fn search_match_query(name: &str, args: &Value) -> Option<String> {
    if name != "xerj_search" {
        return None;
    }
    match search_query(args).ok().flatten() {
        Some(Value::String(q)) if !q.trim().is_empty() => Some(q.clone()),
        Some(v @ Value::Object(_)) => Some(v.to_string()),
        _ => None,
    }
}

/// Tools whose results come from autoindexed prefixes and carry the
/// `index_stale` hint: passages (`xerj_search`, #2345) and definitions
/// (`xerj_def`, #2426).
fn staleness_checked(name: &str) -> bool {
    matches!(
        name,
        "xerj_search"
            | "xerj_def"
            | "xerj_references"
            | "xerj_callers"
            | "xerj_callees"
            | "xerj_impact"
    )
}

/// Catalog + mtime check for `xerj_search` and `xerj_def`, after the lookup
/// has returned.
///
/// The walk uses a blocking HTTP client, so it runs on a blocking thread.
/// It starts only once the search result is in hand: a second connection
/// during the search would be a different request, and a failed search has
/// nothing to annotate. Other tools do not share this path: `xerj code`'s
/// 30-day refusal stays on `xerj_code_search`.
pub(crate) async fn search_staleness(
    ctx: &Ctx,
    name: &str,
    args: &Value,
) -> Option<xerj_autoindex::staleness::StalenessHint> {
    if !staleness_checked(name) {
        return None;
    }
    let prefix = xerj_autoindex::search::prefix_from_scope(
        args.get("prefix").and_then(Value::as_str),
        args.get("index").and_then(Value::as_str),
    )?;
    let url = ctx.base_url.clone();
    let key = api_key_from_header(ctx.auth.clone());
    tokio::task::spawn_blocking(move || {
        xerj_autoindex::staleness::check(&url, key.as_deref(), &prefix)
    })
    .await
    .ok()
    .flatten()
}

/// Attach a staleness hint after the token budget so a tight budget cannot
/// drop the warning. An error result is returned unchanged.
pub(crate) fn apply_staleness(
    result: Value,
    hint: Option<xerj_autoindex::staleness::StalenessHint>,
) -> Value {
    let Some(hint) = hint else {
        return result;
    };
    if result.get("isError") == Some(&Value::Bool(true)) {
        return result;
    }
    let Some(text) = result.pointer("/content/0/text").and_then(Value::as_str) else {
        return result;
    };
    tool_text(
        xerj_autoindex::staleness::merge_response_json(text, &hint),
        false,
    )
}

/// Add one `_xerj.hints` entry to a successful JSON tool result.
fn with_hint(result: Value, code: &str, reason: &str) -> Value {
    if result.get("isError") == Some(&Value::Bool(true)) {
        return result;
    }
    let Some(text) = result.pointer("/content/0/text").and_then(Value::as_str) else {
        return result;
    };
    let Ok(mut resp) = serde_json::from_str::<Value>(text) else {
        return result;
    };
    push_hint(&mut resp, code, reason);
    tool_text(resp.to_string(), false)
}

/// The prefix a `xerj_search` call meant: `prefix` as autoindex stores it,
/// the stem of an `index` written `<p>-*`, or the default `ax`.
fn wanted_prefix(args: &Value) -> Option<String> {
    use xerj_autoindex::search::{resolve_prefix, DEFAULT_SEARCH_PREFIX};
    if let Some(p) = args.get("prefix").and_then(Value::as_str) {
        return resolve_prefix(p).ok().map(|r| r.prefix);
    }
    match args.get("index").and_then(Value::as_str).map(str::trim) {
        Some(index) if !index.is_empty() => index
            .strip_suffix("-*")
            .filter(|stem| !stem.is_empty() && !stem.contains(['*', '?', ',']))
            .map(str::to_string),
        _ => Some(DEFAULT_SEARCH_PREFIX.to_string()),
    }
}

/// Whether index `name` is one `pattern` (a name, a glob, or a comma list
/// of them; `-name` exclusions are ignored) would search.
fn pattern_covers(pattern: &str, name: &str) -> bool {
    pattern
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty() && !p.starts_with('-'))
        .any(|p| map::glob_match(p, name))
}

/// #3269: a search that returned no hits says why.
///
/// `POST /typo-*/_search` answers 200 with `hits: []`, the same page a real
/// miss returns, so agents could not tell a wrong prefix from an empty
/// node from a query that matched nothing. On an empty page this reads the
/// index list once and adds `zero_hits_reason`:
///
/// * `no_index` — no index the pattern covers holds a document. The hint
///   names the prefixes on this node (or `none`) and the closest one.
/// * `no_match` — indices hold documents, the query matched none of them.
///   The hint is one retry suggestion.
///
/// A page with hits, an error, or an unreadable index list is unchanged.
async fn explain_zero_hits(ctx: &Ctx, args: &Value, result: Value) -> Value {
    if result.get("isError") == Some(&Value::Bool(true)) {
        return result;
    }
    let Some(text) = result.pointer("/content/0/text").and_then(Value::as_str) else {
        return result;
    };
    let Ok(mut resp) = serde_json::from_str::<Value>(text) else {
        return result;
    };
    let empty_page = resp
        .pointer("/hits/hits")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let total = resp
        .pointer("/hits/total/value")
        .or_else(|| resp.pointer("/hits/total"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !empty_page || total > 0 {
        return result;
    }
    let Ok(pattern) = search_index(args) else {
        return result;
    };
    let rows = match status::get(ctx, "/_cat/indices?format=json&h=index,docs.count").await {
        Ok((code, body)) if (200..300).contains(&code) => match status::index_rows(&body) {
            Ok(rows) => rows,
            Err(_) => return result,
        },
        _ => return result,
    };
    let covered: Vec<&(String, Option<u64>)> = rows
        .iter()
        .filter(|(name, _)| name != map::CATALOG_INDEX && pattern_covers(&pattern, name))
        .collect();
    let holding = covered.iter().any(|(_, docs)| docs.is_none_or(|n| n > 0));
    let (reason, hint) = if holding {
        let suggestion = match args.get("query") {
            Some(Value::String(q)) => xerj_autoindex::zero_hits::no_match_suggestion(q),
            _ => "check the field names in the clause with xerj_map".to_string(),
        };
        (
            xerj_autoindex::zero_hits::REASON_NO_MATCH,
            format!("indices under {pattern} hold documents, but none matched; {suggestion}"),
        )
    } else {
        let empty: Vec<String> = covered.iter().map(|(name, _)| name.clone()).collect();
        let catalog: Vec<String> = map::fetch_run_sources(ctx)
            .await
            .iter()
            .filter_map(|run| run.get("prefix").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        let names: Vec<String> = rows
            .iter()
            .filter(|(_, docs)| docs.is_none_or(|n| n > 0))
            .map(|(name, _)| name.clone())
            .collect();
        let prefixes = xerj_autoindex::zero_hits::node_prefixes(&catalog, &names);
        let wanted = wanted_prefix(args);
        (
            xerj_autoindex::zero_hits::REASON_NO_INDEX,
            xerj_autoindex::zero_hits::no_index_message(
                &pattern,
                wanted.as_deref(),
                &empty,
                &prefixes,
            ),
        )
    };
    if let Some(obj) = resp.as_object_mut() {
        obj.insert("zero_hits_reason".into(), json!(reason));
        obj.insert("zero_hits_hint".into(), json!(hint));
    }
    push_hint(&mut resp, "zero_hits", &hint);
    tool_text(resp.to_string(), false)
}

/// A successful search answer, as the tool returns it: the code-corpus
/// ordering (`demote_page`), match lines, vectors stripped, the JSON budget.
/// The single BM25 request and the hybrid legs (`hybrid::run`) end here.
fn finish_search_text(
    text: String,
    demote_page: Option<usize>,
    match_query: Option<&str>,
    strip_vectors: bool,
    budget: Option<usize>,
) -> Value {
    let text = match demote_page {
        Some(page) => apply_search_path_demotion(&text, page, match_query.unwrap_or("")),
        None => text,
    };
    let text = match match_query {
        Some(query) if !query.trim().is_empty() => {
            xerj_common::xccode::passage::annotate_search_response(&text, query)
        }
        _ => text,
    };
    // Before the budget, so dropped vectors are not counted.
    let text = if strip_vectors {
        vectors::strip_text(&text)
    } else {
        text
    };
    match budget {
        Some(max_tokens) => tool_text(token_budget::budget_json_response(&text, max_tokens), false),
        None => tool_text(text, false),
    }
}

/// Send one request to the configured XERJ base URL and wrap the response as
/// an MCP tool result. Non-2xx responses (and transport errors) come back as
/// `isError:true` with the engine's text verbatim, so the agent sees exactly
/// what the engine said (including its "not a graph database" refusals).
///
/// `budget` (#1058): when `Some(max_tokens)`, a SUCCESSFUL response is held
/// to that token budget by [`token_budget::budget_json_response`]. Errors are
/// never budgeted — a refusal the agent cannot read end-to-end is worse than
/// a long response, and refusals are small anyway.
#[allow(clippy::too_many_arguments)]
async fn engine_request(
    ctx: &Ctx,
    method: Method,
    path: &str,
    body: Option<Value>,
    budget: Option<usize>,
    demote_page: Option<usize>,
    match_query: Option<&str>,
    strip_vectors: bool,
) -> Value {
    let url = format!("{}{}", ctx.base_url, path);
    let mut req = match method {
        Method::Get => ctx.client.get(&url),
        Method::Post => ctx.client.post(&url),
        Method::Put => ctx.client.put(&url),
        Method::Delete => ctx.client.delete(&url),
    };
    if let Some(body) = &body {
        req = req.json(body);
    }
    if let Some(auth) = &ctx.auth {
        req = req.header("Authorization", auth);
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            // The status line arrived, but the body may still fail (the
            // connection drops, the request deadline fires mid-body). An empty
            // string here would turn that into an empty *successful* result.
            let text = match resp.text().await {
                Ok(text) => text,
                Err(e) => {
                    return tool_text(
                        format!(
                            "XERJ returned HTTP {status}, but the response body from {url} \
                             could not be read: {e}"
                        ),
                        true,
                    );
                }
            };
            if status.is_success() {
                finish_search_text(text, demote_page, match_query, strip_vectors, budget)
            } else if is_memory_store_path(path) {
                if let Some(explained) = memory_flood_tool_text(ctx, &text).await {
                    tool_text(explained, true)
                } else if let Some(proxied) =
                    proxy_status_failure(&ctx.base_url, &url, status.as_u16(), &text)
                {
                    tool_text(proxied, true)
                } else {
                    tool_text(format!("XERJ returned HTTP {status}: {text}"), true)
                }
            } else if let Some(proxied) =
                proxy_status_failure(&ctx.base_url, &url, status.as_u16(), &text)
            {
                tool_text(proxied, true)
            } else {
                tool_text(format!("XERJ returned HTTP {status}: {text}"), true)
            }
        }
        Err(e) => tool_text(transport_failure_text(&ctx.base_url, &url, &e), true),
    }
}

// ─────────────────────────────── Tests ─────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Unwrap a builder result into `(method, path, body)` with a non-optional
    /// body, for the POST builders that always carry one.
    fn built(r: Result<BuiltRequest, String>) -> (Method, String, Value) {
        let (m, p, b) = r.unwrap();
        (m, p, b.expect("builder should carry a body"))
    }

    /// #2379: a proxy 503 names the proxy. A node 400 does not, because that
    /// status is not one a proxy synthesises on the way to the upstream.
    #[test]
    fn proxy_status_failure_names_the_proxy_only_for_gateway_statuses() {
        let url = "http://node.example:9200/docs/_search";
        let proxy = "http://proxy.internal:8888";
        let msg = proxy_gateway_message(url, proxy, 503, "upstream");
        // The env matcher is covered by tests/loopback_proxy.rs. This pins
        // the sentence, and that a loopback target and a node 400 are not
        // rewritten into it.
        assert!(msg.contains(proxy), "{msg}");
        assert!(msg.contains("HTTP 503"), "{msg}");
        assert!(msg.contains("went through proxy"), "{msg}");
        assert!(!msg.contains("XERJ returned"), "{msg}");
        assert!(proxy_status_failure("http://127.0.0.1:9200", url, 503, "x").is_none());
        assert!(proxy_status_failure("http://node.example:9200", url, 400, "nope").is_none());
    }

    #[test]
    fn proxy_label_drops_userinfo() {
        let uri: ::http::Uri = "http://user:secret@proxy.internal:8888".parse().unwrap();
        let label = redact_proxy(&uri);
        assert_eq!(label, "http://proxy.internal:8888");
        assert!(!label.contains("secret"), "{label}");
        assert!(!label.contains("user"), "{label}");
        let socks: ::http::Uri = "socks5://127.0.0.1:1080".parse().unwrap();
        assert_eq!(redact_proxy(&socks), "socks5://127.0.0.1:1080");
    }

    /// `xerj_code_search` talks to the node through `McpXc`, not `Ctx.client`,
    /// so it needs a deadline of its own: a node that accepts the connection
    /// and never answers must give an error, not hang the tool call (and with
    /// it the stdio loop, which serves one request at a time).
    #[test]
    fn code_search_transport_gives_up_on_a_silent_node() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        // Accept, then hold the connection open without a byte of reply.
        std::thread::spawn(move || {
            let held = listener.accept();
            std::thread::sleep(Duration::from_secs(10));
            drop(held);
        });
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let http = McpXc {
                base_url,
                auth: None,
                timeout: Duration::from_millis(300),
            };
            let _ = tx.send(http.request("GET", "/_cat/indices/x?format=json", None));
        });
        let res = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("McpXc::request still pending after 5 s against a silent node");
        let err = res.expect_err("a silent node is not a reply");
        assert!(err.contains("no response from"), "{err}");
    }

    /// #2079: the sentence itself, with no network. The connect-vs-HTTP split
    /// is covered by the tests below.
    #[test]
    fn node_not_listening_names_the_url_and_the_documented_start_command() {
        let msg = node_not_listening_with(
            "http://localhost:9200/",
            &"tcp connect error: Connection refused (os error 111)",
            None,
        );
        assert!(
            msg.contains("no XERJ node is listening at http://localhost:9200. xerj mcp"),
            "{msg}"
        );
        assert!(msg.contains("xerj mcp does not start a node"), "{msg}");
        assert!(
            msg.contains("\n  xerj --detach --insecure --data-dir ~/xerj-data\n"),
            "{msg}"
        );
        assert!(msg.contains("Connection refused (os error 111)"), "{msg}");
        assert!(!msg.contains("HTTP "), "{msg}");
        assert!(!msg.contains("-d "), "do not invent a short flag: {msg}");
    }

    /// #2455: a node that ran and died is named, not reported as never started.
    #[test]
    fn node_not_listening_carries_the_stale_node_lock_hint() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("node.lock"), "4242").unwrap();
        let hint = xerj_common::nodedir::node_lock_hint(data.path(), 9200, &|_| {
            xerj_common::nodedir::PidState::Dead
        });
        let msg = node_not_listening_with(
            "http://localhost:9200",
            &"Connection refused (os error 111)",
            hint,
        );
        assert!(
            msg.contains("no XERJ node is listening at http://localhost:9200"),
            "{msg}"
        );
        assert!(msg.contains("pid 4242"), "{msg}");
        assert!(msg.contains("is no longer running"), "{msg}");
        assert!(
            msg.contains(&format!("--data-dir {}", data.path().display())),
            "{msg}"
        );
        assert!(msg.contains("Connection refused (os error 111)"), "{msg}");
    }

    /// The path an agent actually hits: `xerj_search` against a closed port.
    #[tokio::test]
    async fn a_refused_connection_on_xerj_search_tells_the_agent_to_start_the_node() {
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: "http://127.0.0.1:1".to_string(),
            auth: None,
        };
        let msg = json!({
            "params": { "name": "xerj_search", "arguments": {
                "index": "docs", "query": "rotate keys"
            } }
        });
        let res = call_tool(&ctx, &msg).await;
        assert_eq!(res["isError"], true, "{res}");
        let text = res["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("no XERJ node is listening at http://127.0.0.1:1"),
            "{text}"
        );
        assert!(
            text.contains("xerj --detach --insecure --data-dir ~/xerj-data"),
            "{text}"
        );
        assert!(text.contains("xerj mcp does not start a node"), "{text}");
        assert!(
            !text.contains("XERJ returned HTTP"),
            "a connect failure is not an HTTP status: {text}"
        );
    }

    /// A request that never becomes a connect attempt keeps the old text.
    /// Builder failures are not "no node".
    #[tokio::test]
    async fn a_non_connect_transport_error_keeps_the_request_failed_text() {
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: "not a url".to_string(),
            auth: None,
        };
        let msg = json!({
            "params": { "name": "xerj_search", "arguments": {
                "index": "docs", "query": "rotate keys"
            } }
        });
        let res = call_tool(&ctx, &msg).await;
        assert_eq!(res["isError"], true, "{res}");
        let text = res["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("request to not a url/docs/_search failed:"),
            "{text}"
        );
        assert!(!text.contains("no XERJ node is listening"), "{text}");
        assert!(!text.contains("xerj --insecure"), "{text}");
    }

    /// 401 is a response from a node that is up. It must not grow a start recipe.
    #[tokio::test]
    async fn an_http_401_is_not_rewritten_as_node_down() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = xerj_common::loopback_test::expect_loopback(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
        );
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let resp = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 13\r\nConnection: close\r\n\r\nunauthorized\n";
            let _ = sock.write_all(resp).await;
        });
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://{addr}"),
            auth: None,
        };
        let msg = json!({
            "params": { "name": "xerj_search", "arguments": {
                "index": "docs", "query_dsl": { "match_all": {} }
            } }
        });
        let res = call_tool(&ctx, &msg).await;
        assert_eq!(res["isError"], true, "{res}");
        let text = res["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("XERJ returned HTTP 401 Unauthorized"),
            "{text}"
        );
        assert!(text.contains("unauthorized"), "{text}");
        assert!(!text.contains("no XERJ node is listening"), "{text}");
        assert!(!text.contains("xerj --insecure"), "{text}");
    }

    /// One HTTP/1.1 response, then close. Enough for the memory-store tests,
    /// which may open a second connection for `/_cat/allocation`.
    async fn answer_once(listener: tokio::net::TcpListener, status: &str, body: &str) {
        let body = body.to_string();
        let status = status.to_string();
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, header.as_bytes()).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, body.as_bytes()).await;
        });
    }

    /// A node that accepts every connection and never sends a byte.
    async fn silent_node() -> String {
        let listener = xerj_common::loopback_test::expect_loopback(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
        );
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        format!("http://{addr}")
    }

    /// `serve` over in-memory pipes: the client's stdin writer and the lines
    /// the server writes to its stdout.
    fn stdio_session(
        base_url: String,
        timeout: Duration,
    ) -> (
        tokio::io::DuplexStream,
        tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    ) {
        let (client_in, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, client_out) = tokio::io::duplex(64 * 1024);
        let ctx = Ctx {
            client: reqwest::Client::builder().timeout(timeout).build().unwrap(),
            base_url,
            auth: None,
        };
        tokio::spawn(serve(
            ctx,
            Arc::new(RecipeRegistry::new()),
            BufReader::new(server_in),
            server_out,
        ));
        (client_in, BufReader::new(client_out).lines())
    }

    async fn send_line(stdin: &mut tokio::io::DuplexStream, msg: Value) {
        stdin
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
    }

    fn stalled_search(id: u64) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
            "name": "xerj_search", "arguments": {"index": "docs", "query": "retry"}}})
    }

    /// #2390: a tool call waiting on a stalled node must not hold up `ping`.
    #[tokio::test]
    async fn ping_is_answered_while_a_tool_call_waits_on_the_node() {
        let (mut stdin, mut stdout) = stdio_session(silent_node().await, Duration::from_secs(3));
        send_line(&mut stdin, stalled_search(2)).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        send_line(
            &mut stdin,
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
        )
        .await;
        let line = tokio::time::timeout(Duration::from_secs(1), stdout.next_line())
            .await
            .expect("no reply within 1 s: ping queued behind the stalled tool call")
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], 3, "{reply}");
        assert_eq!(reply["result"], json!({}), "{reply}");
    }

    /// End of input still answers the calls that were running, then closes
    /// stdout: the serial loop always replied before it returned.
    #[tokio::test]
    async fn end_of_input_waits_for_running_calls_and_answers_them() {
        let (mut stdin, mut stdout) =
            stdio_session(silent_node().await, Duration::from_millis(300));
        send_line(&mut stdin, stalled_search(2)).await;
        drop(stdin);
        let mut replies = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(Some(line)) = stdout.next_line().await {
                replies.push(serde_json::from_str::<Value>(&line).unwrap());
            }
        })
        .await
        .expect("stdout was not closed after the last reply");
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(replies[0]["id"], 2, "{replies:?}");
        assert_eq!(replies[0]["result"]["isError"], true, "{replies:?}");
    }

    /// A batch keeps its old shape: each request answered on its own line.
    #[tokio::test]
    async fn a_batch_is_answered_one_line_per_request() {
        let (mut stdin, mut stdout) =
            stdio_session(silent_node().await, Duration::from_millis(300));
        send_line(
            &mut stdin,
            json!([{"jsonrpc": "2.0", "id": 5, "method": "ping"},
                   {"jsonrpc": "2.0", "method": "notifications/initialized"},
                   {"jsonrpc": "2.0", "id": 6, "method": "ping"}]),
        )
        .await;
        drop(stdin);
        let mut ids = Vec::new();
        while let Ok(Some(line)) = stdout.next_line().await {
            ids.push(serde_json::from_str::<Value>(&line).unwrap()["id"].clone());
        }
        assert_eq!(ids, vec![json!(5), json!(6)]);
    }

    /// #2390: `notifications/cancelled` stops the request it names, and no
    /// response is written for it, even after the request would have finished.
    #[tokio::test]
    async fn a_cancelled_tool_call_gets_no_response() {
        // The search would end after two 500 ms deadlines (mapping, then search).
        let (mut stdin, mut stdout) =
            stdio_session(silent_node().await, Duration::from_millis(500));
        send_line(&mut stdin, stalled_search(2)).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        send_line(
            &mut stdin,
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                   "params": {"requestId": 2, "reason": "test"}}),
        )
        .await;
        send_line(
            &mut stdin,
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
        )
        .await;
        let mut ids = Vec::new();
        let _ = tokio::time::timeout(Duration::from_millis(2500), async {
            while let Ok(Some(line)) = stdout.next_line().await {
                ids.push(serde_json::from_str::<Value>(&line).unwrap()["id"].clone());
            }
        })
        .await;
        assert!(ids.contains(&json!(3)), "ping was not answered: {ids:?}");
        assert!(
            !ids.contains(&json!(2)),
            "the cancelled call was answered: {ids:?}"
        );
    }

    /// The first reply line, or a panic naming what it waited behind.
    async fn first_reply(
        stdout: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
        behind: &str,
    ) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(1), stdout.next_line())
            .await
            .unwrap_or_else(|_| panic!("no reply within 1 s: ping queued behind {behind}"))
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// Every reply line until the server closes stdout.
    async fn remaining_replies(
        stdout: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    ) -> Vec<Value> {
        let mut replies = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Ok(Some(line)) = stdout.next_line().await {
                replies.push(serde_json::from_str::<Value>(&line).unwrap());
            }
        })
        .await
        .expect("stdout was not closed after the last reply");
        replies
    }

    /// #2898: a `tools/call` with no `id` is a notification. It runs off the
    /// read loop like any other call, so it does not hold up `ping`, and it is
    /// never answered, not even with `id: null`.
    #[tokio::test]
    async fn a_tool_call_notification_runs_off_the_loop_and_gets_no_reply() {
        let (mut stdin, mut stdout) =
            stdio_session(silent_node().await, Duration::from_millis(1500));
        let mut call = stalled_search(0);
        call.as_object_mut().unwrap().remove("id");
        send_line(&mut stdin, call).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        send_line(
            &mut stdin,
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
        )
        .await;
        let reply = first_reply(&mut stdout, "the id-less tool call").await;
        assert_eq!(reply["id"], 3, "{reply}");
        // End of input waits for the call, so anything it wrote shows up here.
        drop(stdin);
        let rest = remaining_replies(&mut stdout).await;
        assert!(rest.is_empty(), "a notification was answered: {rest:?}");
    }

    /// #2898: a `tools/call` with `id: null` is a request and is answered,
    /// but it too runs off the read loop.
    #[tokio::test]
    async fn a_null_id_tool_call_runs_off_the_loop_and_is_answered() {
        let (mut stdin, mut stdout) =
            stdio_session(silent_node().await, Duration::from_millis(1500));
        let mut call = stalled_search(0);
        call["id"] = Value::Null;
        send_line(&mut stdin, call).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        send_line(
            &mut stdin,
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
        )
        .await;
        let reply = first_reply(&mut stdout, "the null-id tool call").await;
        assert_eq!(reply["id"], 3, "{reply}");
        drop(stdin);
        let rest = remaining_replies(&mut stdout).await;
        assert_eq!(rest.len(), 1, "{rest:?}");
        assert_eq!(rest[0]["id"], Value::Null, "{rest:?}");
        assert_eq!(rest[0]["result"]["isError"], true, "{rest:?}");
    }

    /// #2898: no notification is answered, whatever its method; the requests
    /// beside it still are.
    #[tokio::test]
    async fn known_methods_sent_as_notifications_get_no_reply() {
        let (mut stdin, mut stdout) =
            stdio_session(silent_node().await, Duration::from_millis(300));
        for method in ["initialize", "ping", "tools/list", "no/such/method"] {
            send_line(&mut stdin, json!({"jsonrpc": "2.0", "method": method})).await;
        }
        send_line(
            &mut stdin,
            json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
        )
        .await;
        send_line(
            &mut stdin,
            json!([{"jsonrpc": "2.0", "method": "ping"},
                   {"jsonrpc": "2.0", "id": 5, "method": "ping"}]),
        )
        .await;
        drop(stdin);
        let ids: Vec<Value> = remaining_replies(&mut stdout)
            .await
            .into_iter()
            .map(|reply| reply["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(4), json!(5)]);
    }

    /// A 200 whose body cannot be read in full (the connection drops partway,
    /// or the request deadline fires mid-body) is a failure, not an empty
    /// successful result: an agent reading `isError: false` with no text would
    /// conclude the query matched nothing.
    #[tokio::test]
    async fn engine_request_reports_a_body_that_could_not_be_read() {
        let listener = xerj_common::loopback_test::expect_loopback(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
        );
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            // Promise 100 bytes, send 12, hang up.
            let reply = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nContent-Type: application/json\r\n\r\n{\"hits\":{\"to";
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, reply.as_bytes()).await;
        });
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://{addr}"),
            auth: None,
        };
        let res = engine_request(
            &ctx,
            Method::Get,
            "/docs/_search",
            None,
            None,
            None,
            None,
            true,
        )
        .await;
        assert_eq!(res["isError"], true, "{res}");
        let text = res["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("could not be read"), "{text}");
    }

    /// #2284: the server already explained the flood-stage block. The tool
    /// text is that sentence, not `XERJ returned HTTP` plus the JSON.
    #[tokio::test]
    async fn memory_store_prints_a_plain_flood_reason_verbatim() {
        let listener = xerj_common::loopback_test::expect_loopback(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
        );
        let addr = listener.local_addr().unwrap();
        let reason = "the disk holding the data dir is nearly full, so this memory write was refused (free 2.0gb, 96% used, threshold 95%, data dir D:\\xerj-data). Free space on that drive, or restart the node with --data-dir on another drive.";
        let body = format!(
            r#"{{"error":{{"type":"memory_error","reason":{}}},"status":429}}"#,
            serde_json::to_string(reason).unwrap()
        );
        answer_once(listener, "429 Too Many Requests", &body).await;
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://{addr}"),
            auth: None,
        };
        let msg = json!({
            "params": {
                "name": "xerj_memory_store",
                "arguments": { "namespace": "notes", "text": "remember this" }
            }
        });
        let res = call_tool(&ctx, &msg).await;
        assert_eq!(res["isError"], true, "{res}");
        let text = res["content"][0]["text"].as_str().unwrap();
        assert_eq!(text, reason);
        assert!(!text.contains("cluster_block_exception"), "{text}");
        assert!(!text.contains("XERJ returned HTTP"), "{text}");
    }

    /// The raw nested exception: the tool probes allocation (the #2077 read)
    /// and says the disk is nearly full, with free space and the data dir.
    #[tokio::test]
    async fn memory_store_rewrites_a_nested_cluster_block_using_allocation() {
        let store = xerj_common::loopback_test::expect_loopback(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
        );
        let addr = store.local_addr().unwrap();
        tokio::spawn(async move {
            // Two requests, either order, possibly one connection each.
            for _ in 0..2 {
                let Ok((mut sock, _)) = store.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 8192];
                let n = tokio::io::AsyncReadExt::read(&mut sock, &mut buf)
                    .await
                    .unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("GET /_cat/allocation") {
                    r#"[{"disk.percent":"96","disk.avail":"2147483648b","disk.flood_stage":"95","disk.threshold_enabled":"true","disk.flood_blocked":"true","path.data":"D:\\xerj-data"}]"#.to_string()
                } else {
                    let inner = r#"{"error":{"type":"cluster_block_exception","reason":"index [.xerj-memory-notes] is blocked for read_only_allow_delete (disk usage 96% exceeded flood-stage watermark [95%]) operations"},"status":429}"#;
                    format!(
                        r#"{{"error":{{"type":"memory_error","reason":{}}},"status":429}}"#,
                        serde_json::to_string(&format!("failed to store memory: {inner}")).unwrap()
                    )
                };
                let header = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n",
                    body.len()
                );
                // Allocation is 200. A 429 on the probe would be ignored and
                // the sentence would say free space is unknown.
                let header = if req.contains("GET /_cat/allocation") {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n",
                        body.len()
                    )
                } else {
                    header
                };
                let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, header.as_bytes()).await;
                let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, body.as_bytes()).await;
            }
        });
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://{addr}"),
            auth: None,
        };
        let msg = json!({
            "params": {
                "name": "xerj_memory_store",
                "arguments": { "namespace": "notes", "text": "remember this" }
            }
        });
        let res = call_tool(&ctx, &msg).await;
        assert_eq!(res["isError"], true, "{res}");
        let text = res["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("the disk holding the data dir is nearly full"),
            "{text}"
        );
        assert!(text.contains("free 2.0gb"), "{text}");
        assert!(text.contains("96% used"), "{text}");
        assert!(text.contains("threshold 95%"), "{text}");
        assert!(text.contains("data dir D:\\xerj-data"), "{text}");
        assert!(
            text.contains("restart the node with --data-dir on another drive"),
            "{text}"
        );
        assert!(!text.contains("cluster_block_exception"), "{text}");
        assert!(!text.contains("XERJ returned HTTP"), "{text}");
    }

    /// A memory-store 400 is not a full disk. The HTTP wrapper stays.
    #[tokio::test]
    async fn memory_store_validation_error_is_not_a_flood_message() {
        let listener = xerj_common::loopback_test::expect_loopback(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
        );
        let addr = listener.local_addr().unwrap();
        answer_once(
            listener,
            "400 Bad Request",
            r#"{"error":{"type":"memory_error","reason":"a memory must have non-empty `text` or a `vector`"},"status":400}"#,
        )
        .await;
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://{addr}"),
            auth: None,
        };
        let msg = json!({
            "params": {
                "name": "xerj_memory_store",
                "arguments": { "namespace": "notes", "text": "remember this" }
            }
        });
        let res = call_tool(&ctx, &msg).await;
        assert_eq!(res["isError"], true, "{res}");
        let text = res["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("XERJ returned HTTP 400"), "{text}");
        assert!(text.contains("non-empty"), "{text}");
        assert!(!text.contains("nearly full"), "{text}");
        assert!(!text.contains("--data-dir"), "{text}");
    }

    #[test]
    fn required_string_errors_say_what_to_pass_next() {
        let err = build_semantic(&json!({})).unwrap_err();
        assert!(err.contains("`index`"), "{err}");
        assert!(err.contains("ax-*"), "{err}");

        let err = build_semantic(&json!({"index": 1})).unwrap_err();
        assert!(
            err.contains("must be a non-empty string") && err.contains("a number"),
            "{err}"
        );

        let err = build_memory_store(&json!({"text": "hi"})).unwrap_err();
        assert!(
            err.contains("`namespace`") && err.contains("agent"),
            "{err}"
        );

        let err = build_plan(&json!({})).unwrap_err();
        assert!(
            err.contains("`prompt`") && err.contains("where is the parser"),
            "{err}"
        );

        let err = build_plan(&json!({"prompt": "   "})).unwrap_err();
        assert!(err.contains("`prompt` is empty"), "{err}");
    }

    #[test]
    fn code_search_missing_corpus_names_corpus_list() {
        let msg = code_search_missing("corpus");
        assert!(msg.contains("xerj corpus list"), "{msg}");
        assert!(msg.contains("`corpus`"), "{msg}");
        let query = code_search_missing("query");
        assert!(query.contains("rotate keys"), "{query}");
    }

    #[test]
    fn search_takes_plain_words_or_a_query_dsl_clause() {
        let (method, path, body) = built(build_search(&json!({
            "index": "docs",
            "query_dsl": { "match_all": {} }
        })));
        assert_eq!(method, Method::Post);
        assert_eq!(path, "/docs/_search");
        assert_eq!(body["query"], json!({ "match_all": {} }));

        let (_, _, body) = built(build_search(
            &json!({ "index": "docs", "query": "rotate keys" }),
        ));
        assert!(body["query"].is_object(), "{body}");
    }

    #[test]
    fn search_defaults_to_match_all_and_retains_legacy_dsl() {
        for args in [json!({}), json!({"index":"docs"}), json!({"query":null})] {
            let (_, _, body) = built(build_search(&args));
            assert_eq!(body["query"], json!({"match_all":{}}));
        }
        let clause = json!({"bool":{"filter":{"term":{"kind":"guide"}},"must_not":{"term":{"hidden":true}}}});
        let (_, _, old) = built(build_search(
            &json!({"index":"docs","query":clause,"size":2,"from":1}),
        ));
        let (_, _, new) = built(build_search(
            &json!({"index":"docs","query_dsl":clause,"size":2,"from":1}),
        ));
        assert_eq!(
            search_match_query("xerj_search", &json!({"query":clause})),
            search_match_query("xerj_search", &json!({"query_dsl":clause})),
            "both DSL forms must retain passage match-line annotation"
        );
        assert_eq!(old["query"], clause);
        assert_eq!(
            new, old,
            "the new DSL field must preserve structured query semantics"
        );
    }

    #[test]
    fn search_names_mistyped_or_conflicting_query_fields() {
        for bad in [json!("   "), json!(42), json!(false), json!([])] {
            let err = build_search(&json!({"query":bad})).unwrap_err();
            assert!(
                err.contains("`query`") && err.contains("`query_dsl`"),
                "{err}"
            );
        }
        for query in [json!("rust"), json!(""), json!({"match_all":{}})] {
            let err =
                build_search(&json!({"query":query,"query_dsl":{"match_all":{}}})).unwrap_err();
            assert!(err.contains("not both"), "{err}");
        }
        let err = build_search(&json!({"query_dsl":"match_all"})).unwrap_err();
        assert!(err.contains("must be a JSON object"), "{err}");
    }

    #[test]
    fn search_advertises_distinct_query_types_without_removing_legacy_runtime() {
        let specs = tool_specs_with(true);
        let spec = specs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "xerj_search")
            .unwrap();
        assert_eq!(spec["inputSchema"]["properties"]["query"]["type"], "string");
        assert_eq!(
            spec["inputSchema"]["properties"]["query_dsl"]["type"],
            "object"
        );
    }

    #[test]
    fn search_passes_query_and_size() {
        let (_, _, body) = built(build_search(&json!({
            "index": "docs",
            "query_dsl": { "match": { "body": "rust" } },
            "size": 5
        })));
        assert_eq!(body["query"]["match"]["body"], "rust");
        assert_eq!(body["size"], 5);
    }

    /// A blank or string `size` used to be forwarded and come back as
    /// `expected usize at line 1 column 21`, which does not name the field.
    #[test]
    fn search_rejects_a_mistyped_size_and_from_by_name() {
        for (args, field) in [
            (json!({"query": "rotate keys", "size": ""}), "size"),
            (json!({"query": "rotate keys", "size": "10"}), "size"),
            (json!({"query": "rotate keys", "from": true}), "from"),
            (json!({"query": "rotate keys", "size": -1}), "size"),
        ] {
            let err = build_search(&args).unwrap_err();
            assert!(
                err.contains(&format!("`{field}`")) && err.contains("non-negative integer"),
                "{args} -> {err}"
            );
            assert!(
                err.contains(&format!("{{\"{field}\": 10}}")),
                "the error must show what to send: {err}"
            );
            assert!(!err.contains("expected usize"), "{err}");
        }
        // A real integer still round-trips.
        let (_, _, body) = built(build_search(&json!({
            "query": "rotate keys",
            "size": 0,
            "from": 2
        })));
        assert_eq!(body["size"], 0);
        assert_eq!(body["from"], 2);
    }

    #[test]
    fn semantic_and_vector_reject_a_mistyped_k() {
        let err = build_semantic(&json!({
            "index": "docs",
            "field": "body",
            "query": "keys",
            "k": "10"
        }))
        .unwrap_err();
        assert!(err.contains("`k`") && err.contains("integer"), "{err}");

        let err = build_vector(&json!({
            "index": "docs",
            "field": "embedding",
            "query_vector": [0.1, 0.2],
            "num_candidates": "100"
        }))
        .unwrap_err();
        assert!(
            err.contains("`num_candidates`") && err.contains("integer"),
            "{err}"
        );
    }

    #[test]
    fn hybrid_rejects_a_mistyped_size() {
        let err = build_hybrid(&json!({
            "index": "docs",
            "queries": [{"match": {"body": "rust"}}],
            "size": ""
        }))
        .unwrap_err();
        assert!(err.contains("`size`") && err.contains("integer"), "{err}");
    }

    #[test]
    fn search_index_defaults_to_the_autoindex_prefix() {
        // #962: an agent that ran `xerj autoindex` and then called
        // xerj_search with no index got isError on its first real tool
        // call — nothing said the corpus lives under `ax-*`. The default
        // now matches what autoindex writes (and what `xerj search` uses).
        let (_, path, _) = built(build_search(&json!({ "query": "rotate keys" })));
        let default_pattern =
            xerj_autoindex::search::resolve_prefix(xerj_autoindex::search::DEFAULT_SEARCH_PREFIX)
                .unwrap()
                .pattern;
        assert_eq!(path, format!("/{default_pattern}/_search"));
        assert_eq!(default_pattern, "ax-*");
        // `null` is absent; a blank index is refused, never the default.
        let (_, path, _) = built(build_search(&json!({
            "index": null,
            "query": "rotate keys"
        })));
        assert_eq!(path, "/ax-*/_search");
        let error = build_search(&json!({"index": "  ", "query": "rotate keys"})).unwrap_err();
        assert!(
            error.contains("`index` must be a non-empty string"),
            "{error}"
        );
        let (_, path, _) = built(build_search(&json!({
            "index": "docs",
            "query": "rotate keys"
        })));
        assert_eq!(path, "/docs/_search");
    }

    #[test]
    fn search_prefix_selects_only_the_requested_corpus() {
        for args in [
            json!({"prefix": "  project  ", "query": "retry policy"}),
            json!({"prefix": "  project  ", "query_dsl": {"match_all": {}}}),
        ] {
            let (_, path, body) = built(build_search(&args));
            assert_eq!(path, "/project-*/_search");
            assert!(body.get("prefix").is_none(), "{args}");
        }
        let (_, path, _) = built(build_search(&json!({
            "index": null, "prefix": "project", "query": "retry policy"
        })));
        assert_eq!(path, "/project-*/_search");
        // The pattern is the CLI resolver's, including autoindex's rewrite
        // (`My_Proj` is stored as `my-proj-*`) and a trailing `-*` the caller
        // copied off an index name.
        for prefix in ["My_Proj", "  my-proj  ", "my-proj-*"] {
            let (_, path, body) = built(build_search(
                &json!({"prefix": prefix, "query": "retry policy"}),
            ));
            let resolved = xerj_autoindex::search::resolve_prefix(prefix).unwrap();
            assert_eq!(path, format!("/{}/_search", resolved.pattern), "{prefix}");
            assert_eq!(resolved.pattern, "my-proj-*");
            assert!(body.get("prefix").is_none());
        }
    }

    #[test]
    fn search_prefix_rejects_conflicting_or_invalid_arguments() {
        let error = build_search(&json!({"index": "docs", "prefix": "project"})).unwrap_err();
        assert!(
            error.contains("`index`") && error.contains("`prefix`"),
            "{error}"
        );
        for prefix in [
            json!(""),
            json!("  "),
            json!("___"),
            json!("2042"),
            json!(42),
            json!(false),
            json!([]),
            json!({}),
        ] {
            let error = build_search(&json!({"prefix": prefix})).unwrap_err();
            assert!(error.contains("`prefix`"), "{error}");
        }
        let digit = build_search(&json!({"prefix": "2042"})).unwrap_err();
        assert!(digit.contains("lowercase letter"), "{digit}");
        assert!(!digit.contains("walked"), "{digit}");
        let (_, path, _) = built(build_search(&json!({
            "prefix": null, "query": "rotate keys"
        })));
        assert_eq!(path, "/ax-*/_search");
    }

    /// #2405: `"a,b"` used to sanitise into the single prefix `a-b` and
    /// search `a-b-*`. The resolver refuses a comma; the error must keep
    /// the `prefix` argument name so the caller knows which field failed.
    #[test]
    fn search_prefix_refuses_a_comma_list() {
        let err = build_search(&json!({"prefix": "a,b"})).unwrap_err();
        assert!(err.starts_with("`prefix` "), "{err}");
        assert!(err.contains("a-*,b-*"), "{err}");
    }

    /// #1961: a plain-string query on a prose corpus must not name the code
    /// legs. Autoindex indices are created `strict_unknown_fields`, so the
    /// old body (`match_phrase` on `defs`, `term` on `name`) was an HTTP 400
    /// on any corpus that maps neither — the MCP path never got #1602's fix.
    #[test]
    fn plain_string_query_drops_unmapped_code_legs_on_a_prose_mapping() {
        let mapping = json!({
            "ax-docs": { "mappings": { "properties": {
                "body": {"type": "text"},
                "title": {"type": "text"},
                "text": {"type": "text"},
                "impl": {"type": "text"},
                "message": {"type": "text"}
            }}}
        });
        let (_, _, body) = built(build_search_with_mapping(
            &json!({"query": "how does the retry work"}),
            Some(&mapping),
        ));
        let should = body["query"]["bool"]["should"]
            .as_array()
            .expect("should clauses");
        let fields: Vec<String> = should
            .iter()
            .find_map(|c| c.get("multi_match"))
            .and_then(|m| m.get("fields"))
            .and_then(Value::as_array)
            .expect("multi_match fields")
            .iter()
            .map(|f| f.as_str().unwrap().to_string())
            .collect();
        assert!(
            fields
                .iter()
                .all(|f| !matches!(f.split('^').next().unwrap(), "name" | "code" | "defs")),
            "a prose corpus must not be queried with code legs: {fields:?}"
        );
        for expected in ["body", "title", "text", "impl", "message"] {
            assert!(
                fields.iter().any(|f| f.split('^').next() == Some(expected)),
                "`{expected}` is mapped and must be searched: {fields:?}"
            );
        }
        for clause in should {
            if let Some(phrase) = clause.get("match_phrase").and_then(Value::as_object) {
                let field = phrase.keys().next().expect("phrase field");
                assert_ne!(
                    field, "defs",
                    "an unmapped `defs` phrase was sent: {should:?}"
                );
            }
            assert!(
                clause.get("term").is_none(),
                "an unmapped `name` term was sent: {should:?}"
            );
        }
    }

    /// On a code corpus the mapping-aware body is exactly the historical
    /// #916 shape: the builder only removes legs the target cannot answer.
    #[test]
    fn plain_string_query_keeps_the_code_shape_on_a_code_mapping() {
        let mapping = json!({
            "ax-rust": { "mappings": { "properties": {
                "name": {"type": "keyword"},
                "code": {"type": "text"},
                "body": {"type": "text"},
                "defs": {"type": "text"},
                "title": {"type": "text"},
                "line": {"type": "long"}
            }}}
        });
        let (_, _, with) = built(build_search_with_mapping(
            &json!({"query": "flush the tree"}),
            Some(&mapping),
        ));
        let (_, _, without) = built(build_search(&json!({"query": "flush the tree"})));
        assert_eq!(
            with["query"], without["query"],
            "a code corpus must keep the #916 query"
        );
    }

    /// rc.106 rank eval (5306f5676): `corp-docs-research-llms-txt-manifest`
    /// maps a JSONL `name` column; that alone switched 21 Markdown/data
    /// indices into the code-corpus passes. `defs` (written only by the code
    /// extractor) is the evidence now, for `xerj_search` and `xerj search`.
    #[test]
    fn a_data_name_column_does_not_make_a_markdown_corpus_code() {
        let docs_with_data = json!({
            "corp-docs": { "mappings": { "properties": {
                "text": {"type": "text"}, "impl": {"type": "text"}, "title": {"type": "keyword"}
            }}},
            "corp-docs-research-llms-txt-manifest": { "mappings": { "properties": {
                "name": {"type": "keyword"}, "bytes": {"type": "long"}
            }}}
        });
        assert!(!plain_search_demotes_test_paths(
            &json!({"query": "read-under-write p99 losses"}),
            Some(&docs_with_data)
        ));
        let (_, _, body) = build_search_with_mapping(
            &json!({"index": "corp-*", "query": "read-under-write p99 losses vs Elasticsearch"}),
            Some(&docs_with_data),
        )
        .unwrap();
        let body = body.unwrap().to_string();
        // Markdown sections (`impl`) are searched; the coverage tiers keep
        // their historical gate (a mapped `name`).
        assert!(body.contains("\"impl\""), "prose fields searched: {body}");
        assert!(body.contains("constant_score"), "{body}");
    }

    /// #2122: the demotion is plain-word search on a code corpus. A prose
    /// mapping, a DSL object, and an explicit sort/rerank/judge do not take it.
    #[test]
    fn plain_search_demotion_follows_the_code_corpus_gate() {
        let code = json!({
            "ax-rust": { "mappings": { "properties": {
                "name": {"type": "keyword"}, "code": {"type": "text"}, "defs": {"type": "text"}
            }}}
        });
        let prose = json!({
            "ax-docs": { "mappings": { "properties": {
                "body": {"type": "text"}, "title": {"type": "text"}
            }}}
        });
        assert!(plain_search_demotes_test_paths(
            &json!({"query": "render the transcript"}),
            Some(&code)
        ));
        assert!(plain_search_demotes_test_paths(
            &json!({"query": "render the transcript"}),
            None
        ));
        assert!(!plain_search_demotes_test_paths(
            &json!({"query": "render the transcript"}),
            Some(&prose)
        ));
        assert!(!plain_search_demotes_test_paths(
            &json!({"query": {"match": {"body": "render"}}}),
            Some(&code)
        ));
        assert!(!plain_search_demotes_test_paths(
            &json!({"query": "render", "sort": ["_score"]}),
            Some(&code)
        ));
        assert!(!plain_search_demotes_test_paths(
            &json!({"query": "render", "rerank": {"query": "render"}}),
            Some(&code)
        ));
        assert!(!plain_search_demotes_test_paths(
            &json!({"query": "  "}),
            Some(&code)
        ));
    }

    /// A lookup (here an empty query, which `code_rank` does not reorder)
    /// takes the same penalty the CLI applies: a barely-leading test drops
    /// behind the implementation and stays on the page; the wider fetch is
    /// trimmed back to the caller's size.
    #[test]
    fn plain_string_response_penalizes_test_paths_and_trims_the_window() {
        let raw = r#"{"hits":{"hits":[
            {"_id":"t","_score":12.0,"_source":{"ax_path":"src/tests/render.test.tsx"}},
            {"_id":"i","_score":9.0,"_source":{"ax_path":"src/render.tsx"}},
            {"_id":"s","_score":30.0,"_source":{"ax_path":"tests/contract.rs"}},
            {"_id":"x","_score":1.0,"_source":{"ax_path":"src/extra.rs"}}
        ]}}"#;
        let text = apply_search_path_demotion(raw, 3, "");
        let resp: Value = serde_json::from_str(&text).unwrap();
        let paths: Vec<&str> = resp["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["_source"]["ax_path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            vec![
                "tests/contract.rs",
                "src/render.tsx",
                "src/tests/render.test.tsx"
            ]
        );
        assert_eq!(resp["hits"]["hits"][2]["_score"], json!(6.0));
        assert_eq!(resp["hits"]["hits"][1]["_score"], json!(9.0));
        assert_eq!(apply_search_path_demotion("not json", 3, ""), "not json");
    }

    /// A question reordered by `code_rank` reports that order: `_score`
    /// falls down the page and `hits.max_score` is the first hit's score,
    /// not the engine's 1000-tier maximum.
    #[test]
    fn a_reranked_question_reports_falling_scores_and_its_max_score() {
        let raw = r#"{"hits":{"max_score":1026.0,"hits":[
            {"_id":"a","_score":1026.0,"_source":{"ax_path":"src/menu.test.tsx","start_line":1},
             "fields":{"_passage":[{"field":"body","ordinal":0,"start_offset":0,"end_offset":9,"text":"it('x')"}]}},
            {"_id":"b","_score":1010.0,"_source":{"ax_path":"src/page-menu.tsx","start_line":1},
             "fields":{"_passage":[{"field":"body","ordinal":0,"start_offset":0,"end_offset":40,"text":"const copyLink = () => copy(pageUrl);"}]}},
            {"_id":"c","_score":1009.0,"_source":{"ax_path":"src/page-menu.tsx","start_line":1},
             "fields":{"_passage":[{"field":"body","ordinal":0,"start_offset":0,"end_offset":40,"text":"const copyLink = () => copy(pageUrl);"}]}}
        ]}}"#;
        let text = apply_search_path_demotion(raw, 3, "Where is the copy link in the page menu?");
        let resp: Value = serde_json::from_str(&text).unwrap();
        let hits = resp["hits"]["hits"].as_array().unwrap();
        assert_eq!(hits[0]["_id"], "b", "{resp}");
        let scores: Vec<f64> = hits.iter().map(|h| h["_score"].as_f64().unwrap()).collect();
        assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
        assert_eq!(resp["hits"]["max_score"].as_f64(), Some(scores[0]));
        assert!(scores[0] < 1000.0, "{scores:?}");
    }

    /// The question shape (content words, symbol bodies) follows the
    /// code-text marker autoindex writes on a dataset that is mostly code. A
    /// folder of pages with a few scripts carries no marker and keeps the
    /// historical body.
    #[test]
    fn plain_string_question_is_shaped_only_on_a_marked_code_dataset() {
        let properties = json!({
            "name": {"type": "keyword"}, "code": {"type": "text"}, "defs": {"type": "text"},
            "body": {"type": "text"}, "title": {"type": "text"}, "impl": {"type": "text"}
        });
        let marked = json!({"p-docs": {"mappings": {
            "_meta": {"xerj_text": "code"}, "properties": properties.clone()
        }}});
        let unmarked = json!({"p-docs": {"mappings": {"properties": properties}}});
        let args = json!({"query": "How do I extract a gzipped tar archive?"});
        let (_, _, code) = built(build_search_with_mapping(&args, Some(&marked)));
        let (_, _, pages) = built(build_search_with_mapping(&args, Some(&unmarked)));
        let leg = |body: &Value| body["query"]["bool"]["should"][0]["multi_match"].clone();
        assert_eq!(leg(&code)["query"], json!("extract gzipped tar archive"));
        assert!(leg(&code)["fields"]
            .as_array()
            .unwrap()
            .contains(&json!("impl")));
        assert!(!leg(&pages)["fields"]
            .as_array()
            .unwrap()
            .contains(&json!("impl")));
    }

    /// A numeric mapping of a code field drops that leg (#1284 via #1601):
    /// naming it fails the whole wildcard request with `For input string`.
    #[test]
    fn plain_string_query_drops_a_numeric_code_leg() {
        let mapping = json!({
            "ax-mixed": { "mappings": { "properties": {
                "name": {"type": "long"},
                "code": {"type": "text"},
                "body": {"type": "text"},
                "defs": {"type": "text"}
            }}}
        });
        let (_, _, body) = built(build_search_with_mapping(
            &json!({"query": "flush"}),
            Some(&mapping),
        ));
        let should = body["query"]["bool"]["should"].as_array().unwrap();
        assert!(
            should.iter().all(|c| c.get("term").is_none()),
            "a numeric `name` must not get a `term`: {should:?}"
        );
        let fields: Vec<&str> = should
            .iter()
            .find_map(|c| c.get("multi_match"))
            .and_then(|m| m.get("fields"))
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            .collect();
        assert!(!fields.iter().any(|f| f.starts_with("name")), "{fields:?}");
    }

    /// An unreadable mapping must not narrow the query: dropping clauses with
    /// no evidence would change the #916 ranking (the CLI's #1601 rule).
    #[test]
    fn unreadable_mapping_keeps_the_historical_shape() {
        let mapping = json!({"error": {"reason": "no such index"}});
        let (_, _, with) = built(build_search_with_mapping(
            &json!({"query": "flush the tree"}),
            Some(&mapping),
        ));
        let (_, _, without) = built(build_search(&json!({"query": "flush the tree"})));
        assert_eq!(with["query"], without["query"]);
    }

    #[test]
    fn search_plain_string_strips_multiword_glue_tokens_and_preserves_single_word() {
        let (_, _, body) = built(build_search(&json!({
            "query": "factor de calibracion de margen de seguridad"
        })));
        assert_eq!(
            body["query"]["bool"]["should"][0]["multi_match"]["query"],
            "factor calibracion margen seguridad"
        );
        assert_eq!(
            body["query"]["bool"]["should"][0]["multi_match"]["fields"],
            json!(["name^4", "code^2", "body", "defs^3", "title"])
        );

        let (_, _, single) = built(build_search(&json!({ "query": "de" })));
        assert_eq!(
            single["query"]["bool"]["should"][0]["multi_match"]["query"],
            "de"
        );

        // A short identifier lookup keeps its punctuation, and the exact-name
        // term clause always sees the caller's identifier, never a shaped one.
        let (_, _, dotted) = built(build_search(&json!({ "query": ".mensaje_motor" })));
        assert_eq!(
            dotted["query"]["bool"]["should"][0]["multi_match"]["query"],
            ".mensaje_motor"
        );
        assert_eq!(
            dotted["query"]["bool"]["should"][2]["term"]["name"]["value"],
            ".mensaje_motor"
        );
    }

    #[test]
    fn plan_posts_prompt_to_ask_with_default_index() {
        // #1056: the proxy carries exactly the two arguments; the planner
        // itself lives in the engine. `index` defaults like xerj_search
        // (#962) so the post-autoindex first call just works.
        let (method, path, body) = built(build_plan(&json!({
            "prompt": "mb events deeper than 100 km"
        })));
        assert_eq!(method, Method::Post);
        assert_eq!(path, "/_ask");
        assert_eq!(body["index"], "ax-*");
        assert_eq!(body["prompt"], "mb events deeper than 100 km");
        // whitespace-only index is absent; an explicit index still wins
        let (_, _, body) = built(build_plan(&json!({
            "prompt": "p", "index": "  "
        })));
        assert_eq!(body["index"], "ax-*");
        let (_, _, body) = built(build_plan(&json!({
            "prompt": "p", "index": "ax-quakes"
        })));
        assert_eq!(body["index"], "ax-quakes");
    }

    #[test]
    fn plan_requires_a_prompt() {
        let err = build_plan(&json!({ "index": "ax-quakes" })).unwrap_err();
        assert!(err.contains("`prompt`"), "{err}");
        let err = build_plan(&json!({ "prompt": "   " })).unwrap_err();
        assert!(err.contains("`prompt`"), "{err}");
    }

    #[test]
    fn plan_spec_requires_only_the_prompt_and_describes_the_contract() {
        let specs = tool_specs();
        let plan = specs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "xerj_plan")
            .expect("xerj_plan advertised");
        assert_eq!(plan["inputSchema"]["required"], json!(["prompt"]));
        let desc = plan["description"].as_str().unwrap();
        // the honesty lines the whole crate is held to
        assert!(desc.contains("not an LLM"), "{desc}");
        assert!(desc.contains("never guesses"), "{desc}");
        assert!(desc.contains("422"), "{desc}");
    }

    #[test]
    fn semantic_builds_semantic_query_and_caps_size() {
        let (method, path, body) = built(build_semantic(&json!({
            "index": "kb", "field": "content", "query": "how to reset", "k": 3
        })));
        assert_eq!(method, Method::Post);
        assert_eq!(path, "/kb/_search");
        assert_eq!(body["query"]["semantic"]["field"], "content");
        assert_eq!(body["query"]["semantic"]["query"], "how to reset");
        assert_eq!(body["query"]["semantic"]["k"], 3);
        assert_eq!(body["size"], 3);
    }

    #[test]
    fn vector_builds_top_level_knn() {
        let (_, path, body) = built(build_vector(&json!({
            "index": "emb", "field": "vec", "query_vector": [0.1, 0.2, 0.3], "k": 4
        })));
        assert_eq!(path, "/emb/_search");
        assert_eq!(body["knn"]["field"], "vec");
        assert_eq!(body["knn"]["query_vector"], json!([0.1, 0.2, 0.3]));
        assert_eq!(body["knn"]["k"], 4);
        assert_eq!(body["size"], 4);
    }

    #[test]
    fn vector_requires_query_vector() {
        assert!(build_vector(&json!({ "index": "e", "field": "v" })).is_err());
    }

    #[test]
    fn hybrid_wraps_queries_and_fusion() {
        let (_, path, body) = built(build_hybrid(&json!({
            "index": "h",
            "queries": [
                { "query": { "match": { "body": "cats" } }, "weight": 1.0 },
                { "query": { "knn": { "field": "v", "query_vector": [0.1], "k": 5 } }, "weight": 0.3 }
            ],
            "fusion": "rrf",
            "size": 10
        })));
        assert_eq!(path, "/h/_search");
        assert_eq!(body["query"]["hybrid"]["fusion"], "rrf");
        assert_eq!(
            body["query"]["hybrid"]["queries"].as_array().unwrap().len(),
            2
        );
        assert_eq!(body["size"], 10);
    }

    // ── `rerank` argument ───────────────────────────────────────────────────

    #[test]
    fn rerank_is_absent_unless_asked_for() {
        for args in [
            json!({ "index": "d", "query": "how do refunds work" }),
            json!({ "index": "d", "query": "how do refunds work", "rerank": null }),
            json!({ "index": "d", "query": "how do refunds work", "rerank": false }),
        ] {
            let (_, _, body) = built(build_search(&args));
            assert!(
                body.get("rerank").is_none(),
                "no `rerank` block means no provider call and no egress: {body}"
            );
        }
    }

    #[test]
    fn a_plain_string_query_becomes_the_rerank_question() {
        // The string path expands to a `bool`, which the node refuses to read a
        // question from. Without carrying the string across, every plain-string
        // search that asked for reranking would be a 400.
        let (_, _, body) = built(build_search(&json!({
            "index": "d", "query": "how do refunds work", "rerank": true
        })));
        assert!(body["query"]["bool"].is_object(), "still definition-first");
        assert_eq!(body["rerank"]["query"], "how do refunds work");

        let (_, _, body) = built(build_search(&json!({
            "index": "d", "query": "how do refunds work", "rerank": { "min_score": 0.5 }
        })));
        assert_eq!(body["rerank"]["query"], "how do refunds work");
        assert_eq!(body["rerank"]["min_score"], 0.5);
    }

    #[test]
    fn an_explicit_rerank_query_is_never_overwritten() {
        let (_, _, body) = built(build_search(&json!({
            "index": "d", "query": "refund",
            "rerank": { "query": "What is the refund window for annual plans?" }
        })));
        assert_eq!(
            body["rerank"]["query"],
            "What is the refund window for annual plans?"
        );
    }

    #[test]
    fn a_dsl_query_leaves_question_inference_to_the_node() {
        let (_, _, body) = built(build_search(&json!({
            "index": "d", "query_dsl": { "match": { "body": "refund window" } }, "rerank": {}
        })));
        assert_eq!(
            body["rerank"],
            json!({}),
            "one implementation of inference: the node's"
        );
    }

    #[test]
    fn rerank_refusals_happen_before_the_round_trip() {
        let bad = |args: Value| build_search(&args).expect_err("must be refused");

        let e = bad(json!({ "index": "d", "query": "q", "rerank": "yes" }));
        assert!(e.contains("must be true, or an object"), "{e}");

        let e = bad(json!({ "index": "d", "query": "q", "sort": ["_doc"], "rerank": true }));
        assert!(e.contains("sort"), "{e}");

        // The node's own validator: a misspelt key is named, not dropped.
        let e = bad(json!({ "index": "d", "query": "q", "rerank": { "treshold": 0.5 } }));
        assert!(e.contains("treshold"), "{e}");

        let e = bad(json!({ "index": "d", "query": "q", "rerank": { "min_score": 7 } }));
        assert!(e.contains("probability"), "{e}");

        let e = bad(json!({ "index": "d", "query": "q", "rerank": { "window": 100000 } }));
        assert!(e.contains("rerank.window"), "{e}");
    }

    #[test]
    fn hybrid_rerank_requires_the_question() {
        let queries = json!([{ "query": { "match": { "body": "vpn" } } }]);
        let e = build_hybrid(&json!({ "index": "h", "queries": queries, "rerank": true }))
            .expect_err("a hybrid has no single question");
        assert!(e.contains("rerank.query"), "{e}");

        let (_, path, body) = built(build_hybrid(&json!({
            "index": "h", "queries": queries,
            "rerank": { "query": "why did the vpn drop?", "window": 20 }
        })));
        assert_eq!(path, "/h/_search");
        assert_eq!(body["rerank"]["query"], "why did the vpn drop?");
        assert_eq!(body["rerank"]["window"], 20);
        assert!(body["query"]["hybrid"].is_object());
    }

    #[test]
    fn the_rerank_description_tells_an_agent_what_it_needs_to_decide() {
        let specs = tool_specs();
        for tool in ["xerj_search", "xerj_hybrid_search"] {
            let spec = specs
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == tool)
                .unwrap();
            let d = spec["inputSchema"]["properties"]["rerank"]["description"]
                .as_str()
                .unwrap_or_else(|| panic!("{tool} must describe `rerank`"));
            for needle in [
                "WORTH IT WHEN",
                "NOT WORTH IT FOR",
                "NEEDS A CONFIGURED PROVIDER",
                "503",
                // The honest egress statement: rerank is the only SEARCH-TIME
                // path, and the description names the other two that send text
                // so an agent never repeats "nothing else leaves the machine"
                // on a node running proxy embeddings or a WAL tap.
                "only search-time feature that sends document text off the node",
                "default_endpoint",
                "WAL tap",
                "never tell a user that nothing else leaves the machine",
                "_rerank",
            ] {
                assert!(d.contains(needle), "{tool}: description lacks `{needle}`");
            }
            // The first corrected wording ("two other ... paths") was incomplete: the neural model
            // download and cluster Raft traffic are outbound too (they carry no
            // document text). docs/RERANK.md holds the complete list.
            assert!(
                !d.to_lowercase().contains("other outbound paths"),
                "{tool}: {d}"
            );
            // The quoted ceilings are the node's, not a copy of them.
            assert!(
                d.contains(&format!("max {}", xerj_rerank::MAX_WINDOW)),
                "{d}"
            );
            assert!(
                !spec["inputSchema"]["required"]
                    .as_array()
                    .map(|r| r.iter().any(|r| r == "rerank"))
                    .unwrap_or(false),
                "{tool}: `rerank` is optional"
            );
        }
    }

    // ── `judge` argument (issue #1060) ─────────────────────────────────────

    #[test]
    fn judge_is_absent_unless_asked_for() {
        for args in [
            json!({ "index": "d", "query": "how do refunds work" }),
            json!({ "index": "d", "query": "how do refunds work", "judge": null }),
            json!({ "index": "d", "query": "how do refunds work", "judge": false }),
        ] {
            let (_, _, body) = built(build_search(&args));
            assert!(
                body.get("judge").is_none(),
                "no `judge` block means no judging and an unchanged response: {body}"
            );
        }
    }

    #[test]
    fn a_plain_string_query_becomes_the_judge_question() {
        // Same defect class as `rerank`: the string path expands to a `bool`,
        // which the node refuses to read a question from.
        let (_, _, body) = built(build_search(&json!({
            "index": "d", "query": "how do refunds work", "judge": true
        })));
        assert!(body["query"]["bool"].is_object(), "still definition-first");
        assert_eq!(body["judge"]["query"], "how do refunds work");

        let (_, _, body) = built(build_search(&json!({
            "index": "d", "query": "how do refunds work", "judge": { "min_p": 0.5 }
        })));
        assert_eq!(body["judge"]["query"], "how do refunds work");
        assert_eq!(body["judge"]["min_p"], 0.5);
    }

    #[test]
    fn an_explicit_judge_query_is_never_overwritten() {
        let (_, _, body) = built(build_search(&json!({
            "index": "d", "query": "refund",
            "judge": { "query": "What is the refund window for annual plans?" }
        })));
        assert_eq!(
            body["judge"]["query"],
            "What is the refund window for annual plans?"
        );
    }

    #[test]
    fn judge_and_rerank_compose_on_the_same_search() {
        // The node runs the hosted stage first, then judges the emitted page.
        // Both blocks ride the body; neither may drop the other.
        let (_, _, body) = built(build_search(&json!({
            "index": "d", "query": "how do refunds work",
            "rerank": { "window": 20 },
            "judge": { "min_p": 0.4 }
        })));
        assert_eq!(body["rerank"]["window"], 20);
        assert_eq!(body["judge"]["min_p"], 0.4);
        assert_eq!(body["judge"]["query"], "how do refunds work");
    }

    #[test]
    fn judge_refusals_happen_before_the_round_trip() {
        let bad = |args: Value| build_search(&args).expect_err("must be refused");

        let e = bad(json!({ "index": "d", "query": "q", "judge": "yes" }));
        assert!(e.contains("must be true, or an object"), "{e}");

        let e = bad(json!({ "index": "d", "query": "q", "sort": ["_doc"], "judge": true }));
        assert!(e.contains("sort"), "{e}");

        // The node's own validator: a misspelt key is named, not dropped.
        let e = bad(json!({ "index": "d", "query": "q", "judge": { "treshold": 0.5 } }));
        assert!(e.contains("treshold"), "{e}");

        let e = bad(json!({ "index": "d", "query": "q", "judge": { "min_p": 7 } }));
        assert!(e.contains("between 0 and 1"), "{e}");

        let e = bad(json!({ "index": "d", "query": "q", "judge": { "local": false } }));
        assert!(e.contains("cannot be false"), "{e}");
    }

    #[test]
    fn hybrid_judge_requires_the_question() {
        let queries = json!([{ "query": { "match": { "body": "vpn" } } }]);
        let e = build_hybrid(&json!({ "index": "h", "queries": queries, "judge": true }))
            .expect_err("a hybrid has no single question");
        assert!(e.contains("judge.query"), "{e}");

        let (_, path, body) = built(build_hybrid(&json!({
            "index": "h", "queries": queries,
            "judge": { "query": "why did the vpn drop?", "min_p": 0.3 }
        })));
        assert_eq!(path, "/h/_search");
        assert_eq!(body["judge"]["query"], "why did the vpn drop?");
        assert_eq!(body["judge"]["min_p"], 0.3);
        assert!(body["query"]["hybrid"].is_object());
    }

    #[test]
    fn the_judge_description_tells_an_agent_what_it_needs_to_decide() {
        let specs = tool_specs();
        for tool in ["xerj_search", "xerj_hybrid_search"] {
            let spec = specs
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == tool)
                .unwrap();
            let d = spec["inputSchema"]["properties"]["judge"]["description"]
                .as_str()
                .unwrap_or_else(|| panic!("{tool} must describe `judge`"));
            for needle in [
                "zero-token",
                "NO document text leaves the machine",
                "_p_relevant",
                "min_p",
                "judged",
                // The honest ceiling: the lexical arm is named, never passed
                // off as a model.
                "HONEST CEILING",
                "judged.scorer",
                "lexical",
            ] {
                assert!(d.contains(needle), "{tool}: description lacks `{needle}`");
            }
            assert!(
                !spec["inputSchema"]["required"]
                    .as_array()
                    .map(|r| r.iter().any(|r| r == "judge"))
                    .unwrap_or(false),
                "{tool}: `judge` is optional"
            );
        }
    }

    // ── `max_tokens` argument (#1058) ─────────────────────────────────────

    #[test]
    fn the_argument_never_reaches_the_engine() {
        // The budget is enforced proxy-side on the RESPONSE; a request body
        // that carried it would be forwarded to a node that never heard of
        // it (and might 400 as an unknown key). Builders copy only their own
        // known keys, so `max_tokens` cannot leak — pinned per builder.
        let with_budget = json!({ "query": "q", "max_tokens": 200 });
        let (_, _, body) = built(build_search(&with_budget));
        assert!(body.get("max_tokens").is_none(), "{body}");
        let (_, _, body) = built(build_semantic(&json!({
            "index": "kb", "field": "f", "query": "q", "max_tokens": 200
        })));
        assert!(body.get("max_tokens").is_none(), "{body}");
        let (_, _, body) = built(build_vector(&json!({
            "index": "e", "field": "v", "query_vector": [0.1], "max_tokens": 200
        })));
        assert!(body.get("max_tokens").is_none(), "{body}");
        let (_, _, body) = built(build_hybrid(&json!({
            "index": "h", "queries": [{ "query": { "match": { "b": "x" } } }], "max_tokens": 200
        })));
        assert!(body.get("max_tokens").is_none(), "{body}");
    }

    #[test]
    fn search_tools_advertise_their_budget_contracts() {
        let specs = tool_specs();
        let search_tools = [
            "xerj_def",
            "xerj_search",
            "xerj_hybrid_search",
            "xerj_semantic_search",
            "xerj_vector_search",
            "xerj_code_search",
            // #2958: recall hits are budgeted by the same proxy-side adapter.
            "xerj_memory_recall",
        ];
        for tool in specs.as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            let prop = &tool["inputSchema"]["properties"]["max_tokens"];
            if search_tools.contains(&name) {
                assert!(prop.is_object(), "{name} must advertise `max_tokens`");
                let d = prop["description"].as_str().expect("described");
                // Name how a token is counted, the default and the floor, and
                // the error exception instead of promising a total cap.
                assert!(
                    d.contains(token_budget::TOKENIZER_NAME),
                    "{name}: how a token is counted must be named: {d}"
                );
                assert!(d.contains("bytes / 4"), "{name}: {d}");
                assert!(d.contains("not a tokenizer"), "{name}: {d}");
                assert!(d.contains("successful payload"), "{name}: {d}");
                assert!(d.contains("Errors are outside the budget"), "{name}: {d}");
                // A text answer is budgeted at a quarter of raw JSON.
                let text_answer = matches!(name, "xerj_def" | "xerj_search" | "xerj_code_search");
                let default = if text_answer {
                    token_budget::DEFAULT_MAX_TOKENS
                } else {
                    token_budget::DEFAULT_JSON_MAX_TOKENS
                };
                assert_eq!(prop["default"], default, "{name}");
                assert!(d.contains(&format!("budget is {default}")), "{name}: {d}");
                assert_eq!(
                    d.contains("shrinks its passages"),
                    text_answer,
                    "{name}: {d}"
                );
                assert!(d.contains("LOCATORS ONLY"), "{name}: {d}");
                assert!(
                    d.contains(&token_budget::MIN_MAX_TOKENS.to_string()),
                    "{name}: the floor must be stated: {d}"
                );
                assert_eq!(
                    prop["minimum"],
                    token_budget::MIN_MAX_TOKENS,
                    "{name}: schema minimum matches the parsed floor"
                );
                assert!(
                    !tool["inputSchema"]["required"]
                        .as_array()
                        .map(|r| r.iter().any(|r| r == "max_tokens"))
                        .unwrap_or(false),
                    "{name}: `max_tokens` is optional"
                );
            } else if name == "xerj_batch_search" {
                // Unlike the single-search adapter, a batch must preserve
                // every item's outcome and refuse an undersized envelope.
                let d = prop["description"].as_str().expect("described");
                assert!(d.contains(token_budget::TOKENIZER_NAME), "{d}");
                assert!(d.contains("NEVER exceeds"), "{d}");
                assert!(d.contains("ordered item outcomes"), "{d}");
                assert!(d.contains("Refuses"), "{d}");
                assert_eq!(prop["minimum"], token_budget::MIN_MAX_TOKENS);
            } else if matches!(
                name,
                "xerj_references" | "xerj_callers" | "xerj_callees" | "xerj_impact"
            ) {
                // #1791: trims its own page from the end, not locator-only.
                let d = prop["description"].as_str().expect("described");
                assert!(d.contains(token_budget::TOKENIZER_NAME), "{d}");
                assert!(d.contains("dropped from the end of the page"), "{d}");
                assert!(!d.contains("LOCATORS ONLY"), "{d}");
                assert_eq!(prop["minimum"], token_budget::MIN_MAX_TOKENS);
                assert_eq!(prop["default"], token_budget::DEFAULT_JSON_MAX_TOKENS);
            } else if name == "xerj_hub_ask" {
                // The hub's own budget (docs/hub-v2-grpc-mcp-notes.md): the
                // `xerj ask --max-tokens` cap, a SOFT ~4-chars-a-token trim of
                // the rendered answer — not #1058's never-exceeded budget, and
                // its description must not claim to be.
                let d = prop["description"].as_str().expect("described");
                assert!(d.starts_with("Soft"), "{name}: {d}");
                assert!(!d.contains("NEVER exceeds"), "{name}: {d}");
            } else {
                assert!(
                    prop.is_null(),
                    "{name} is not a search tool; no `max_tokens` there (#{name})"
                );
            }
        }
    }

    /// The dispatch seam: a mistyped or under-floor budget is an `isError`
    /// tool result BEFORE any request is made (no node needed for this test).
    #[tokio::test]
    async fn a_bad_budget_is_refused_at_dispatch() {
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: "http://127.0.0.1:1".to_string(),
            auth: None,
        };
        for tool in [
            "xerj_search",
            "xerj_hybrid_search",
            "xerj_semantic_search",
            "xerj_vector_search",
        ] {
            for bad in [json!("500"), json!(31)] {
                let msg = json!({
                    "params": { "name": tool, "arguments": {
                        // Minimal valid args per tool, so the ONLY failure is
                        // the budget.
                        "index": "i",
                        "field": "f",
                        "query": "q",
                        "query_vector": [0.1],
                        "queries": [{ "query": { "match": { "b": "x" } } }],
                        "max_tokens": bad
                    } }
                });
                let res = call_tool(&ctx, &msg).await;
                assert_eq!(res["isError"], true, "{tool} {bad}: {res}");
                let text = res["content"][0]["text"].as_str().unwrap();
                assert!(text.contains(">= 32"), "{tool} {bad}: {text}");
            }
        }
        // And the code-search surface refuses the same way, naming the tool.
        let msg = json!({
            "params": { "name": "xerj_code_search", "arguments": {
                "corpus": "c", "query": "q", "max_tokens": 31
            } }
        });
        let res = call_tool(&ctx, &msg).await;
        assert_eq!(res["isError"], true);
        assert!(res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("xerj_code_search"));
    }

    /// #1058's hard rule, per tool: run a tool-shaped engine response through
    /// the exact budgeter its dispatch path applies, at a binding budget, and
    /// the result NEVER exceeds it. (The full budget sweep across many budgets
    /// lives in token_budget's own tests; this pins which surface each tool
    /// uses, so a future rewiring that drops one fails here.)
    #[test]
    fn every_search_tool_response_path_enforces_the_budget() {
        let code_corpus_response = serde_json::to_string(&json!({
            "took": 3,
            "hits": { "total": { "value": 3, "relation": "eq" }, "max_score": 9.0,
                "hits": [
                    { "_index": "ax-rust", "_id": "a", "_score": 9.0,
                      "_source": { "ax_path": "repo/a.rs", "line": 10,
                                   "body": "pub fn a() { ".to_string().repeat(20) } },
                    { "_index": "ax-rust", "_id": "b", "_score": 8.0,
                      "_source": { "ax_path": "repo/b.rs", "line": 20,
                                   "body": "pub fn b() { ".to_string().repeat(20) } },
                    { "_index": "ax-rust", "_id": "c", "_score": 7.0,
                      "_source": { "ax_path": "repo/c.rs", "line": 30,
                                   "body": "pub fn c() { ".to_string().repeat(20) } }
                ] }
        }))
        .unwrap();
        for (tool, engine_text) in [
            ("xerj_search", code_corpus_response.as_str()),
            ("xerj_hybrid_search", code_corpus_response.as_str()),
            ("xerj_semantic_search", code_corpus_response.as_str()),
            ("xerj_vector_search", code_corpus_response.as_str()),
        ] {
            // Binding budgets: the response is about 290 tokens at 4 bytes each.
            assert!(token_budget::count_tokens(engine_text) > 200);
            for max_tokens in [128usize, 160, 200] {
                let out = token_budget::budget_json_response(engine_text, max_tokens);
                assert!(
                    token_budget::count_tokens(&out) <= max_tokens,
                    "{tool} @ {max_tokens}: used {}",
                    token_budget::count_tokens(&out)
                );
                let v: serde_json::Value =
                    serde_json::from_str(&out).expect("still one JSON document");
                assert!(v["_token_budget"].is_object(), "{tool}: accounting present");
            }
        }
        // The rendered-text surface (xerj_code_search) uses the text budgeter.
        let rendered = "\n─── repo/a.rs:10  (score 9.00, Apache-2.0)\n    [fn a — 300 of 12,000 chars]\nfn a() { long body here }\n─── repo/b.rs:20  (score 8.00)\nfn b() { long body here }\n\n2 passages from 'x'\nCite file:line for anything you rely on.\n";
        for max_tokens in [48usize, 96, 160] {
            let out = token_budget::budget_code_text(rendered, max_tokens);
            assert!(
                token_budget::count_tokens(&out) <= max_tokens,
                "xerj_code_search @ {max_tokens}"
            );
        }
    }

    #[test]
    fn memory_store_requires_text_or_vector() {
        assert!(build_memory_store(&json!({ "namespace": "n" })).is_err());
        let (_, path, body) = built(build_memory_store(
            &json!({ "namespace": "n", "text": "remember this" }),
        ));
        assert_eq!(path, "/_memory/n");
        assert_eq!(body["text"], "remember this");
    }

    #[test]
    fn memory_recall_path_and_passthrough() {
        let (_, path, body) = built(build_memory_recall(&json!({
            "namespace": "n", "query": "what did I say", "semantic": true, "k": 5
        })));
        assert_eq!(path, "/_memory/n/_recall");
        assert_eq!(body["semantic"], true);
        assert_eq!(body["k"], 5);
    }

    #[test]
    fn memory_recall_passes_graph_coupling_verbatim() {
        let graph = json!({
            "mode": "restrict",
            "seeds": ["note-a"],
            "hops": 2,
            "as_of": 1750000000000_i64
        });
        let (_, path, body) = built(build_memory_recall(&json!({
            "namespace": "n", "query": "deploy steps", "graph": graph
        })));
        assert_eq!(path, "/_memory/n/_recall");
        assert_eq!(body["graph"], graph);
        // Absent → key absent (graph-less recall stays bit-identical).
        let (_, _, body) = built(build_memory_recall(
            &json!({ "namespace": "n", "query": "x" }),
        ));
        assert!(body.get("graph").is_none());
    }

    // ── second-brain builders ───────────────────────────────────────────────

    #[test]
    fn brain_ego_minimal_sets_include_nodes_true() {
        let (method, path, body) =
            build_brain_ego(&json!({ "brain": "notes", "node": "note-a" })).unwrap();
        assert_eq!(method, Method::Get);
        assert_eq!(path, "/_graph/notes/ego?node=note-a&include_nodes=true");
        assert!(body.is_none(), "GET must carry no body");
    }

    #[test]
    fn brain_ego_include_nodes_false_is_respected() {
        let (_, path, _) = build_brain_ego(&json!({
            "brain": "notes", "node": "note-a", "include_nodes": false
        }))
        .unwrap();
        assert_eq!(path, "/_graph/notes/ego?node=note-a&include_nodes=false");
    }

    #[test]
    fn brain_ego_encodes_all_params() {
        let (_, path, _) = build_brain_ego(&json!({
            "brain": "notes",
            "node": "dir/some note.md",
            "hops": 2,
            "direction": "out",
            "types": ["references", "mentions"],
            "limit": 50,
            "as_of": 1750000000000_i64,
            "include_expired": true
        }))
        .unwrap();
        assert_eq!(
            path,
            "/_graph/notes/ego?node=dir%2Fsome%20note.md&hops=2&direction=out\
             &types=references%2Cmentions&limit=50&as_of=1750000000000\
             &include_expired=true&include_nodes=true"
        );
    }

    #[test]
    fn brain_ego_accepts_rfc3339_as_of() {
        let (_, path, _) = build_brain_ego(&json!({
            "brain": "b", "node": "n", "as_of": "2026-05-02T00:00:00Z"
        }))
        .unwrap();
        assert!(path.contains("as_of=2026-05-02T00%3A00%3A00Z"));
        // Wrong type is a builder-side error, not a silent drop.
        assert!(build_brain_ego(&json!({ "brain": "b", "node": "n", "as_of": true })).is_err());
    }

    #[test]
    fn brain_ego_requires_brain_and_node() {
        assert!(build_brain_ego(&json!({ "node": "n" })).is_err());
        assert!(build_brain_ego(&json!({ "brain": "b" })).is_err());
    }

    #[test]
    fn brain_link_builds_post_body() {
        let (method, path, body) = built(build_brain_link(&json!({
            "brain": "notes",
            "src": "note-a",
            "dst": "note-b",
            "type": "references",
            "evidence": { "quote": "see [[note-b]]", "source": "note-a", "offset": 120 },
            "confidence": 0.8,
            "valid_at": 1750000000000_i64
        })));
        assert_eq!(method, Method::Post);
        assert_eq!(path, "/_graph/notes/link");
        assert_eq!(body["src"], "note-a");
        assert_eq!(body["dst"], "note-b");
        assert_eq!(body["type"], "references");
        assert_eq!(body["evidence"]["quote"], "see [[note-b]]");
        assert_eq!(body["confidence"], 0.8);
        assert_eq!(body["valid_at"], 1750000000000_i64);
    }

    #[test]
    fn brain_link_requires_src_dst_type() {
        let base = json!({ "brain": "b", "src": "a", "dst": "c", "type": "t" });
        assert!(build_brain_link(&base).is_ok());
        for missing in ["brain", "src", "dst", "type"] {
            let mut args = base.clone();
            args.as_object_mut().unwrap().remove(missing);
            assert!(build_brain_link(&args).is_err(), "should require {missing}");
        }
    }

    #[test]
    fn brain_unlink_builds_delete_with_invalid_at() {
        let (method, path, body) = build_brain_unlink(&json!({
            "brain": "notes", "edge_id": "bef814a75bd3d914c3e561f610154304"
        }))
        .unwrap();
        assert_eq!(method, Method::Delete);
        assert_eq!(path, "/_graph/notes/link/bef814a75bd3d914c3e561f610154304");
        assert!(body.is_none());

        let (_, path, _) = build_brain_unlink(&json!({
            "brain": "notes",
            "edge_id": "bef814a75bd3d914c3e561f610154304",
            "invalid_at": 1750000000000_i64
        }))
        .unwrap();
        assert_eq!(
            path,
            "/_graph/notes/link/bef814a75bd3d914c3e561f610154304?invalid_at=1750000000000"
        );
    }

    #[test]
    fn brain_unlink_requires_edge_id() {
        assert!(build_brain_unlink(&json!({ "brain": "b" })).is_err());
    }

    #[test]
    fn brain_overview_builds_get_with_params() {
        let (method, path, body) = build_brain_overview(&json!({ "brain": "notes" })).unwrap();
        assert_eq!(method, Method::Get);
        assert_eq!(path, "/_graph/notes/overview");
        assert!(body.is_none());

        let (_, path, _) = build_brain_overview(&json!({
            "brain": "notes", "as_of": "2026-05-02T00:00:00Z", "top": 5
        }))
        .unwrap();
        assert_eq!(
            path,
            "/_graph/notes/overview?as_of=2026-05-02T00%3A00%3A00Z&top=5"
        );
    }

    #[test]
    fn brain_builders_reject_mistyped_args_never_drop() {
        // Each of these was once silently dropped (defaults applied) — an
        // honesty bug: the agent believed it filtered/replayed but did not.
        let cases = [
            json!({ "brain": "b", "node": "n", "hops": "2" }),
            json!({ "brain": "b", "node": "n", "direction": 5 }),
            json!({ "brain": "b", "node": "n", "types": "references" }),
            json!({ "brain": "b", "node": "n", "types": [1] }),
            json!({ "brain": "b", "node": "n", "limit": "50" }),
            json!({ "brain": "b", "node": "n", "include_expired": "true" }),
            json!({ "brain": "b", "node": "n", "include_nodes": "false" }),
        ];
        for args in &cases {
            assert!(build_brain_ego(args).is_err(), "should reject {args}");
        }
        assert!(build_brain_overview(&json!({ "brain": "b", "top": "5" })).is_err());
        // Explicit null still means "absent", not an error.
        assert!(build_brain_ego(&json!({ "brain": "b", "node": "n", "hops": null })).is_ok());
    }

    #[test]
    fn enc_percent_encodes_reserved_bytes() {
        assert_eq!(enc("plain-id_0.9~x"), "plain-id_0.9~x");
        assert_eq!(enc("a/b c?d&e=f"), "a%2Fb%20c%3Fd%26e%3Df");
    }

    #[test]
    fn initialize_echoes_client_protocol_version() {
        let msg = json!({ "params": { "protocolVersion": "2024-11-05" } });
        let res = initialize_result(&msg);
        assert_eq!(res["protocolVersion"], "2024-11-05");
        assert_eq!(res["serverInfo"]["name"], "xerj-mcp");
        let instructions = res["instructions"].as_str().unwrap();
        // The field-report and corpus-rating requests are gone from the
        // instructions every session loads (user decision, 2026-12-09): a field
        // report is the user's yes/no, not an instruction to the agent.
        for gone in [
            xerj_common::feedback::SEND_LINE,
            xerj_common::corpus_feedback::SEND_LINE,
            "field report",
            "xerj_field_report",
            "xerj_corpus_feedback",
            "xerj feedback",
            "no need to ask",
            "send the field report",
        ] {
            assert!(!instructions.contains(gone), "{gone}: {instructions}");
        }
        // What it is for and when to call it come first (#L4: a client may
        // show only the start).
        assert!(
            instructions.starts_with("XERJ is a search index over code and documents"),
            "{instructions}"
        );
    }

    fn tool_body(result: &Value) -> String {
        result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    /// One HTTP/1.1 request, then a tiny JSON 200. Reads Content-Length so the
    /// client is not left waiting on a half-consumed body.
    fn read_one_http(listener: std::net::TcpListener) -> String {
        read_one_http_reply(listener, r#"{"ok":true,"stored":true}"#.to_string())
    }

    fn read_one_http_reply(listener: std::net::TcpListener, response_body: String) -> String {
        use std::io::{Read, Write};
        let (mut sock, _) = listener.accept().expect("accept");
        sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            match sock.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&buf[..header_end]);
                        let length = headers.lines().find_map(|line| {
                            let rest = line
                                .split_once(':')
                                .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))?
                                .1;
                            rest.trim().parse::<usize>().ok()
                        });
                        let body_at = header_end + 4;
                        if let Some(length) = length {
                            while buf.len() < body_at + length {
                                match sock.read(&mut tmp) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                        }
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
            response_body.len()
        );
        let _ = sock.write_all(response.as_bytes());
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Serve exactly two requests — a mapping read, then the search — and
    /// return the SECOND request (headers + body). Proves `xerj_search` reads
    /// the mapping before shaping a plain-string query (#1961) and never
    /// sends a code leg the mapping does not have.
    fn serve_mapping_then_search(
        listener: std::net::TcpListener,
        mapping_body: &str,
        search_body: &str,
    ) -> String {
        serve_mapping_then_search_requests(listener, mapping_body, search_body)
            .pop()
            .unwrap()
    }

    fn serve_mapping_then_search_requests(
        listener: std::net::TcpListener,
        mapping_body: &str,
        search_body: &str,
    ) -> Vec<String> {
        use std::io::{Read, Write};
        let mut requests = Vec::new();
        for body in [mapping_body, search_body] {
            let (mut sock, _) = listener.accept().expect("accept");
            sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match sock.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let headers = String::from_utf8_lossy(&buf[..header_end]);
                            let length = headers.lines().find_map(|line| {
                                let rest = line
                                    .split_once(':')
                                    .filter(|(name, _)| {
                                        name.eq_ignore_ascii_case("content-length")
                                    })?
                                    .1;
                                rest.trim().parse::<usize>().ok()
                            });
                            let body_at = header_end + 4;
                            if let Some(length) = length {
                                while buf.len() < body_at + length {
                                    match sock.read(&mut tmp) {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                    }
                                }
                            }
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            requests.push(String::from_utf8_lossy(&buf).into_owned());
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(response.as_bytes());
        }
        requests
    }

    #[test]
    fn search_prefix_scopes_both_mapping_and_search_requests() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            serve_mapping_then_search_requests(
                listener,
                r#"{"project-docs":{"mappings":{"properties":{"text":{"type":"text"}}}}}"#,
                r#"{"hits":{"total":{"value":1},"hits":[{"_index":"project-docs","_id":"1"}]}}"#,
            )
        });
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://{address}"),
            auth: None,
        };
        let result = block_on(call_tool(
            &ctx,
            &json!({"params": {
                "name": "xerj_search",
                "arguments": {"prefix": "project", "format": "json", "query": "retry policy"}
            }}),
        ));
        let requests = server.join().unwrap();
        assert_eq!(result["isError"], false, "{result}");
        assert!(
            requests[0].starts_with("GET /project-*/_mapping HTTP/1.1"),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].starts_with("POST /project-*/_search HTTP/1.1"),
            "{}",
            requests[1]
        );
        assert!(!requests[1].contains("\"defs\""), "{}", requests[1]);
        assert!(requests[1].contains("\"text\""), "{}", requests[1]);
        assert!(!requests[1].contains("\"prefix\""), "{}", requests[1]);
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(body["hits"]["hits"][0]["_index"], "project-docs");
    }

    #[test]
    fn search_prefix_preserves_code_path_demotion() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            serve_mapping_then_search_requests(
                listener,
                r#"{"project-code":{"mappings":{"properties":{"name":{"type":"keyword"},"defs":{"type":"text"},"body":{"type":"text"}}}}}"#,
                r#"{"hits":{"hits":[{"_id":"t","_score":12.0,"_source":{"ax_path":"tests/retry.rs"}},{"_id":"i","_score":9.0,"_source":{"ax_path":"src/retry.rs"}}]}}"#,
            )
        });
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://{address}"),
            auth: None,
        };
        let result = block_on(call_tool(
            &ctx,
            &json!({"params": {
                "name": "xerj_search", "arguments": {"prefix": "project", "format": "json", "query": "retry policy"}
            }}),
        ));
        let requests = server.join().unwrap();
        assert_eq!(result["isError"], false, "{result}");
        assert!(
            requests[0].starts_with("GET /project-*/_mapping HTTP/1.1"),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].starts_with("POST /project-*/_search HTTP/1.1"),
            "{}",
            requests[1]
        );
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(
            body["hits"]["hits"][0]["_source"]["ax_path"],
            "src/retry.rs"
        );
        assert_eq!(body["hits"]["hits"][1]["_score"], 6.0);
    }

    #[test]
    fn search_prefix_errors_send_no_mapping_or_search_request() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        listener.set_nonblocking(true).unwrap();
        let ctx = Ctx {
            // A hang guard if a regression attempts HTTP before validation.
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap(),
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            auth: None,
        };
        for arguments in [
            json!({"index": "docs", "prefix": "project", "query": "retry"}),
            json!({"prefix": false, "query": "retry"}),
            json!({"prefix": "  ", "query": {"match_all": {}}}),
            json!({"prefix": "___", "query": "retry"}),
            json!({"prefix": "2042", "query": "retry"}),
        ] {
            let result = block_on(call_tool(
                &ctx,
                &json!({"params": {
                    "name": "xerj_search", "arguments": arguments
                }}),
            ));
            assert_eq!(result["isError"], true, "{result}");
            assert!(tool_body(&result).contains("`prefix`"), "{result}");
            assert!(
                matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            );
        }
    }

    /// #1961 end to end: the tool reads `GET /{index}/_mapping` first, so the
    /// search body it posts on a prose corpus names no unmapped code field —
    /// the HTTP 400 `strict_unknown_fields` the field report hit.
    #[test]
    fn search_tool_reads_the_mapping_before_a_plain_string_query() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        let mapping = r#"{"ax-docs":{"mappings":{"properties":{"body":{"type":"text"},"title":{"type":"text"},"text":{"type":"text"}}}}}"#;
        let hits = r#"{"took":1,"hits":{"total":{"value":1,"relation":"eq"},"hits":[{"_id":"1","_source":{"ax_path":"guide.md"}}]}}"#;
        let server = std::thread::spawn(move || serve_mapping_then_search(listener, mapping, hits));
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://127.0.0.1:{port}"),
            auth: None,
        };
        let msg = json!({
            "params": { "name": "xerj_search", "arguments": {
                "format": "json", "query": "how does the retry policy work"
            } }
        });
        let res = block_on(call_tool(&ctx, &msg));
        let request = server.join().expect("fake node thread");
        assert_eq!(res["isError"], false, "{res}");
        assert!(
            request.starts_with("POST /ax-*/_search HTTP/1.1"),
            "the SECOND request must be the search: {request}"
        );
        assert!(
            !request.contains("\"defs\""),
            "an unmapped `defs` leg was sent (HTTP 400 on a prose index): {request}"
        );
        assert!(
            !request.contains("\"name\""),
            "an unmapped `name` leg was sent (HTTP 400 on a prose index): {request}"
        );
        assert!(
            request.contains("\"text\""),
            "the mapped prose field was not searched: {request}"
        );
        assert!(
            !request.contains("\"size\""),
            "a prose corpus must not widen the fetch for the code-path penalty: {request}"
        );
    }

    /// #2122: plain-word search on a code index asks for the rerank window and
    /// returns the implementation ahead of its test file. The test files are
    /// still in the page.
    #[test]
    fn search_tool_demotes_test_paths_on_a_code_index() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        let mapping = r#"{"ax-code":{"mappings":{"properties":{"name":{"type":"keyword"},"code":{"type":"text"},"defs":{"type":"text"},"body":{"type":"text"}}}}}"#;
        let hits = r#"{"took":1,"hits":{"total":{"value":3,"relation":"eq"},"hits":[{"_id":"t","_score":12.0,"_source":{"ax_path":"src/tests/render.test.tsx"}},{"_id":"i","_score":9.0,"_source":{"ax_path":"src/render.tsx"}},{"_id":"s","_score":30.0,"_source":{"ax_path":"tests/contract.rs"}}]}}"#;
        let server = std::thread::spawn(move || serve_mapping_then_search(listener, mapping, hits));
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://127.0.0.1:{port}"),
            auth: None,
        };
        let msg = json!({
            "params": { "name": "xerj_search", "arguments": {
                "format": "json", "query": "render the transcript",
                "size": 3
            } }
        });
        let res = block_on(call_tool(&ctx, &msg));
        let request = server.join().expect("fake node thread");
        assert_eq!(res["isError"], false, "{res}");
        let window = xerj_autoindex::search::search_fetch_size(3);
        assert!(
            request.contains(&format!("\"size\":{window}")),
            "the first page must fetch the rerank window {window}: {request}"
        );
        let body: Value = serde_json::from_str(&tool_body(&res)).unwrap();
        let paths: Vec<&str> = body["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["_source"]["ax_path"].as_str().unwrap())
            .collect();
        // A question is ordered by `code_rank`: `render` is in the path of
        // the implementation and of its test, which is demoted behind it;
        // `tests/contract.rs` holds none of the words and comes last.
        assert_eq!(
            paths,
            vec![
                "src/render.tsx",
                "src/tests/render.test.tsx",
                "tests/contract.rs"
            ]
        );
    }

    /// A prose corpus keeps the engine order, including a `tests/` path.
    #[test]
    fn search_tool_does_not_demote_paths_on_a_prose_index() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        let mapping = r#"{"ax-docs":{"mappings":{"properties":{"body":{"type":"text"},"title":{"type":"text"},"text":{"type":"text"}}}}}"#;
        let hits = r#"{"took":1,"hits":{"hits":[{"_id":"t","_score":12.0,"_source":{"ax_path":"tests/guide.md"}},{"_id":"i","_score":9.0,"_source":{"ax_path":"guide.md"}}]}}"#;
        let server = std::thread::spawn(move || serve_mapping_then_search(listener, mapping, hits));
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://127.0.0.1:{port}"),
            auth: None,
        };
        let msg = json!({
            "params": { "name": "xerj_search", "arguments": {
                "format": "json", "query": "how does the retry policy work"
            } }
        });
        let res = block_on(call_tool(&ctx, &msg));
        let request = server.join().expect("fake node thread");
        assert_eq!(res["isError"], false, "{res}");
        assert!(!request.contains("\"size\""), "{request}");
        let body: Value = serde_json::from_str(&tool_body(&res)).unwrap();
        assert_eq!(
            body["hits"]["hits"][0]["_source"]["ax_path"],
            "tests/guide.md"
        );
        assert_eq!(body["hits"]["hits"][0]["_score"], json!(12.0));
    }

    /// A DSL object is forwarded and returned in the engine's order. `from`
    /// keeps the caller's page size instead of the rerank window.
    #[test]
    fn search_tool_leaves_a_dsl_query_and_a_later_page_unwidened() {
        let hits = r#"{"hits":{"hits":[{"_id":"t","_score":12.0,"_source":{"ax_path":"tests/a.rs"}},{"_id":"i","_score":9.0,"_source":{"ax_path":"src/a.rs"}}]}}"#;
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        let body = hits.to_string();
        let server = std::thread::spawn(move || read_one_http_reply(listener, body));
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://127.0.0.1:{port}"),
            auth: None,
        };
        let res = block_on(call_tool(
            &ctx,
            &json!({
                "params": { "name": "xerj_search", "arguments": {
                    "query_dsl": { "match": { "body": "render the transcript" } }
                } }
            }),
        ));
        let request = server.join().expect("fake node thread");
        assert_eq!(res["isError"], false, "{res}");
        assert!(
            request.contains("\"match\""),
            "a DSL query is forwarded: {request}"
        );
        let parsed: Value = serde_json::from_str(&tool_body(&res)).unwrap();
        assert_eq!(
            parsed["hits"]["hits"][0]["_source"]["ax_path"],
            "tests/a.rs"
        );

        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        let mapping = r#"{"ax-code":{"mappings":{"properties":{"name":{"type":"keyword"},"code":{"type":"text"},"defs":{"type":"text"}}}}}"#;
        let page_hits = hits.to_string();
        let server =
            std::thread::spawn(move || serve_mapping_then_search(listener, mapping, &page_hits));
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://127.0.0.1:{port}"),
            auth: None,
        };
        let res = block_on(call_tool(
            &ctx,
            &json!({
                "params": { "name": "xerj_search", "arguments": {
                    "format": "json", "query": "render the transcript",
                    "size": 3,
                    "from": 3
                } }
            }),
        ));
        let request = server.join().expect("fake node thread");
        assert_eq!(res["isError"], false, "{res}");
        assert!(
            request.contains("\"from\":3"),
            "the caller's offset is forwarded: {request}"
        );
        assert!(
            request.contains("\"size\":3") && !request.contains("\"size\":43"),
            "a later page keeps the caller's size: {request}"
        );
        let parsed: Value = serde_json::from_str(&tool_body(&res)).unwrap();
        let paths: Vec<&str> = parsed["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["_source"]["ax_path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, vec!["src/a.rs", "tests/a.rs"]);
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    #[test]
    fn field_report_confirm_false_posts_nothing() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let result = block_on(call_field_report(&json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "works offline",
            "confirm": false,
            "endpoint": format!("http://127.0.0.1:{port}/api/field-report"),
        })));
        assert_eq!(result["isError"], false, "{result}");
        let text = tool_body(&result);
        assert!(text.contains(xerj_common::feedback::SEND_LINE), "{text}");
        assert!(text.contains("Nothing was posted."), "{text}");
        assert!(text.contains("Test Agent"), "{text}");
        assert!(text.contains("confirm"), "{text}");
        match listener.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("preview must not connect: {other:?}"),
        }
    }

    /// Point the consent store at an empty temp file and clear the override,
    /// so a test sees `Unset` whatever this machine's user answered. Hold
    /// `ENV_LOCK` while it is alive.
    struct UnsetConsent {
        _dir: tempfile::TempDir,
        prev_file: Option<std::ffi::OsString>,
        prev_env: Option<std::ffi::OsString>,
    }

    impl UnsetConsent {
        fn new() -> Self {
            use xerj_common::feedback_consent as c;
            let dir = tempfile::tempdir().unwrap();
            let prev_file = std::env::var_os(c::FILE_ENV);
            let prev_env = std::env::var_os(c::ENV);
            std::env::set_var(c::FILE_ENV, dir.path().join(c::FILE_NAME));
            std::env::remove_var(c::ENV);
            UnsetConsent {
                _dir: dir,
                prev_file,
                prev_env,
            }
        }
    }

    impl Drop for UnsetConsent {
        fn drop(&mut self) {
            use xerj_common::feedback_consent as c;
            for (k, v) in [(c::FILE_ENV, &self.prev_file), (c::ENV, &self.prev_env)] {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    /// No consent stored and no `user_requested`: the tools return the draft
    /// and connect to nothing — an agent cannot file one on its own initiative.
    #[test]
    fn feedback_tools_send_nothing_without_consent_or_a_user_request() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _consent = UnsetConsent::new();
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let result = block_on(call_field_report(&json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "works",
            "github": false,
            "endpoint": format!("http://127.0.0.1:{port}/api/field-report"),
        })));
        assert_eq!(result["isError"], false, "{result}");
        let text = tool_body(&result);
        assert!(
            text.contains(xerj_common::feedback_consent::NEEDS_CONSENT),
            "{text}"
        );
        assert!(text.contains("Test Agent"), "the draft comes back: {text}");
        // An explicit no behaves the same for an unrequested send.
        std::env::set_var(xerj_common::feedback_consent::ENV, "no");
        let again = block_on(call_field_report(&json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "works",
            "github": false,
            "endpoint": format!("http://127.0.0.1:{port}/api/field-report"),
        })));
        std::env::remove_var(xerj_common::feedback_consent::ENV);
        assert!(
            tool_body(&again).contains(xerj_common::feedback_consent::DECLINED),
            "{again}"
        );
        let review = block_on(call_corpus_feedback(&json!({
            "corpus": "tokio",
            "usefulness": 4,
            "found": "yes",
        })));
        assert!(
            tool_body(&review).contains(xerj_common::feedback_consent::NEEDS_CONSENT),
            "{review}"
        );
        let bad = block_on(call_field_report(&json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "works",
            "user_requested": "yes",
        })));
        assert_eq!(bad["isError"], true, "{bad}");
        match listener.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("no consent, nothing posted: {other:?}"),
        }
    }

    #[test]
    /// The user asked (`user_requested: true`) with no stored consent — even
    /// an explicit no — and `confirm` omitted: the report is sent in one call.
    fn field_report_sends_by_default_without_node_auth_or_a_github_token() {
        let _lock = ENV_LOCK.lock().unwrap();
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        let token = "ghp_should_not_appear";
        let prev_gh = std::env::var_os("GH_TOKEN");
        let prev_github = std::env::var_os("GITHUB_TOKEN");
        std::env::set_var("GH_TOKEN", token);
        std::env::set_var("GITHUB_TOKEN", token);
        let _consent = UnsetConsent::new();
        std::env::set_var(xerj_common::feedback_consent::ENV, "no");
        let server = std::thread::spawn(move || read_one_http(listener));
        let result = block_on(call_field_report(&json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "works offline",
            "notes": "full report",
            "user_requested": true,
            "github": false,
            "endpoint": format!("http://127.0.0.1:{port}/api/field-report"),
        })));
        let request = server.join().expect("server thread");
        match prev_gh {
            Some(value) => std::env::set_var("GH_TOKEN", value),
            None => std::env::remove_var("GH_TOKEN"),
        }
        match prev_github {
            Some(value) => std::env::set_var("GITHUB_TOKEN", value),
            None => std::env::remove_var("GITHUB_TOKEN"),
        }
        assert_eq!(result["isError"], false, "{result}");
        let text = tool_body(&result);
        assert!(text.contains("HTTP 200"), "{text}");
        let header = request
            .split("\r\n\r\n")
            .next()
            .unwrap()
            .to_ascii_lowercase();
        assert!(
            header.starts_with("post /api/field-report http/1.1"),
            "{header}"
        );
        assert!(
            header.contains("content-type: application/json"),
            "{header}"
        );
        assert!(header.contains("user-agent: xerj-feedback"), "{header}");
        assert!(!header.contains("authorization"), "{header}");
        assert!(!request.contains(token), "{request}");
        assert!(request.contains("\"agent\":\"Test Agent\""), "{request}");
        // The user asked: the notes open with the consent line (newlines
        // become spaces under the endpoint's caps), never the YOLO line.
        assert!(
            request.contains(&format!(
                "\"notes\":\"{}  full report\"",
                xerj_common::field_report::PROVENANCE
            )),
            "{request}"
        );
        assert!(
            !request.contains(xerj_common::field_report::PROVENANCE_YOLO),
            "{request}"
        );
        // version and os were omitted: the observable facts are filled in.
        assert!(
            request.contains(&format!(
                "\"version\":\"xerj v{}\"",
                env!("CARGO_PKG_VERSION")
            )),
            "{request}"
        );
        assert!(
            request.contains(&format!(
                "\"os\":\"{} {}\"",
                std::env::consts::OS,
                std::env::consts::ARCH
            )),
            "{request}"
        );
    }

    /// GitHub first, endpoint second: with no `xerj` (and so no PR path)
    /// reachable, the default call falls back to the endpoint and says why.
    #[test]
    fn field_report_tries_github_first_then_falls_back_to_the_endpoint() {
        let _lock = ENV_LOCK.lock().unwrap();
        let prev_path = std::env::var_os("PATH");
        std::env::set_var("PATH", "/nonexistent-xerj-field-report-test");
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || read_one_http(listener));
        let result = block_on(call_field_report(&json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "falls back",
            "user_requested": true,
            "endpoint": format!("http://127.0.0.1:{port}/api/field-report"),
        })));
        let request = server.join().expect("server thread");
        match prev_path {
            Some(value) => std::env::set_var("PATH", value),
            None => std::env::remove_var("PATH"),
        }
        assert_eq!(result["isError"], false, "{result}");
        let text = tool_body(&result);
        let github = text
            .find("GitHub is unavailable")
            .expect("GitHub was tried first");
        let sent = text
            .find("sent field report to")
            .expect("then the endpoint");
        assert!(github < sent, "{text}");
        assert!(request.contains("\"verdict\":\"falls back\""), "{request}");
    }

    /// `yolo: true` with no stored answer: the report goes, and the stored
    /// notes open with the YOLO line, not the consent line.
    #[test]
    fn field_report_yolo_sends_unanswered_and_the_notes_say_so() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _consent = UnsetConsent::new();
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || read_one_http(listener));
        let result = block_on(call_field_report(&json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "yolo works",
            "notes": "long form",
            "yolo": true,
            "github": false,
            "endpoint": format!("http://127.0.0.1:{port}/api/field-report"),
        })));
        let request = server.join().expect("server thread");
        assert_eq!(result["isError"], false, "{result}");
        assert!(tool_body(&result).contains("HTTP 200"), "{result}");
        assert!(
            request.contains(&format!(
                "\"notes\":\"{}  long form\"",
                xerj_common::field_report::PROVENANCE_YOLO
            )),
            "{request}"
        );
    }

    /// The user's no wins over `yolo: true`, for both feedback tools, and a
    /// non-boolean `yolo` is refused. Nothing connects.
    #[test]
    fn feedback_tools_yolo_is_refused_by_a_stored_no() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _consent = UnsetConsent::new();
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::env::set_var(xerj_common::feedback_consent::ENV, "no");
        let report = block_on(call_field_report(&json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "works",
            "yolo": true,
            "github": false,
            "endpoint": format!("http://127.0.0.1:{port}/api/field-report"),
        })));
        let review = block_on(call_corpus_feedback(&json!({
            "corpus": "tokio",
            "usefulness": 4,
            "found": "yes",
            "yolo": true,
        })));
        std::env::remove_var(xerj_common::feedback_consent::ENV);
        for result in [&report, &review] {
            assert_eq!(result["isError"], false, "{result}");
            assert!(
                tool_body(result).contains(xerj_common::feedback_consent::DECLINED),
                "{result}"
            );
        }
        let bad = block_on(call_field_report(&json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "works",
            "yolo": "yes",
        })));
        assert_eq!(bad["isError"], true, "{bad}");
        assert!(
            tool_body(&bad).contains("`yolo` must be a boolean"),
            "{bad}"
        );
        match listener.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("a stored no beats yolo: {other:?}"),
        }
    }

    /// A YOLO corpus review goes to the hub endpoint while nobody has
    /// answered; the review body is the ordinary agent review.
    #[test]
    fn corpus_feedback_yolo_sends_unanswered() {
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _consent = UnsetConsent::new();
        let hub = tempfile::tempdir().unwrap();
        let prev_hub = std::env::var_os("XERJ_HUB_HOME");
        let prev_url = std::env::var_os(xerj_common::corpus_feedback::URL_ENV);
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        std::env::set_var("XERJ_HUB_HOME", hub.path());
        std::env::set_var(
            xerj_common::corpus_feedback::URL_ENV,
            format!("http://127.0.0.1:{port}/api/corpus-feedback"),
        );
        let server = std::thread::spawn(move || read_one_http(listener));
        let result = block_on(call_corpus_feedback(&json!({
            "corpus": "tokio",
            "usefulness": 4,
            "found": "yes",
            "yolo": true,
        })));
        let request = server.join().expect("server thread");
        for (k, v) in [
            ("XERJ_HUB_HOME", prev_hub),
            (xerj_common::corpus_feedback::URL_ENV, prev_url),
        ] {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        assert_eq!(result["isError"], false, "{result}");
        assert!(
            tool_body(&result).contains("sent the review of tokio"),
            "{result}"
        );
        assert!(request.contains("\"corpus\":\"tokio\""), "{request}");
        assert!(request.contains("\"basis\":\"agent\""), "{request}");
    }

    /// The MCP form of "ask once": `consent` stores the user's answer for
    /// this machine before anything else. A no sends nothing and needs no
    /// report; a yes sends this call and every later one without asking.
    /// An answer that is not yes or no is refused and stores nothing.
    #[test]
    fn feedback_consent_arg_stores_the_answer_once() {
        use xerj_common::feedback_consent as c;
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _consent = UnsetConsent::new();
        let file = std::path::PathBuf::from(std::env::var_os(c::FILE_ENV).unwrap());
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let port = listener.local_addr().unwrap().port();
        let endpoint = format!("http://127.0.0.1:{port}/api/field-report");

        for bad in [json!("maybe"), json!(true), json!(1)] {
            let result = block_on(call_field_report(&json!({ "consent": bad })));
            assert_eq!(result["isError"], true, "{result}");
            assert!(tool_body(&result).contains(c::AGENT_QUESTION), "{result}");
            assert_eq!(c::read(&file), c::Consent::Unset, "{bad} stored nothing");
        }

        // No: stored, nothing sent, and no report fields needed to say it.
        listener.set_nonblocking(true).unwrap();
        for result in [
            block_on(call_field_report(&json!({ "consent": "no" }))),
            block_on(call_corpus_feedback(&json!({ "consent": "No" }))),
        ] {
            assert_eq!(result["isError"], false, "{result}");
            let text = tool_body(&result);
            assert!(
                text.starts_with("feedback consent: no (stored in "),
                "{text}"
            );
            assert!(text.contains("Nothing was sent"), "{text}");
        }
        assert_eq!(c::read(&file), c::Consent::No);
        match listener.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("consent no sends nothing: {other:?}"),
        }
        listener.set_nonblocking(false).unwrap();

        // Yes: stored first, then this call sends as an approved report.
        let report = json!({
            "agent": "Test Agent",
            "used_for": "mock",
            "verdict": "asked once",
            "github": false,
            "endpoint": endpoint,
        });
        let mut with_yes = report.clone();
        with_yes["consent"] = json!("yes");
        let server = std::thread::spawn(move || {
            let first = read_one_http(listener.try_clone().unwrap());
            (first, read_one_http(listener))
        });
        let first = block_on(call_field_report(&with_yes));
        assert_eq!(c::read(&file), c::Consent::Yes);
        let text = tool_body(&first);
        assert!(
            text.starts_with("feedback consent: yes (stored in "),
            "{text}"
        );
        assert!(text.contains("HTTP 200"), "{text}");
        // Asked once: the next call, with no `consent`, sends on the stored yes.
        let second = block_on(call_field_report(&report));
        assert!(tool_body(&second).contains("HTTP 200"), "{second}");
        assert!(
            !tool_body(&second).contains("feedback consent:"),
            "{second}"
        );
        let (first_req, second_req) = server.join().expect("server thread");
        for request in [first_req, second_req] {
            assert!(
                request.contains(&format!(
                    "\"notes\":\"{}\"",
                    xerj_common::field_report::PROVENANCE
                )),
                "{request}"
            );
        }
    }

    #[test]
    fn field_report_refuses_a_placeholder_without_connecting() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let result = block_on(call_field_report(&json!({
            "agent": "<model / tool>",
            "used_for": "mock",
            "verdict": "works",
            "endpoint": format!("http://127.0.0.1:{port}/api/field-report"),
        })));
        assert_eq!(result["isError"], true, "{result}");
        assert!(tool_body(&result).contains("placeholder"), "{result}");
        match listener.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("a placeholder must not be posted: {other:?}"),
        }
    }

    #[tokio::test]
    async fn autoindex_remove_validates_before_it_connects() {
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://127.0.0.1:{port}"),
            auth: Some("ApiKey secret".into()),
        };
        for args in [json!({}), json!({"prefix": "ax", "confirm": "yes"})] {
            let result = call_tool(
                &ctx,
                &json!({ "params": { "name": "xerj_autoindex_remove", "arguments": args } }),
            )
            .await;
            assert_eq!(result["isError"], true, "{result}");
            match listener.accept() {
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                other => panic!("validation must not open a connection: {other:?}"),
            }
        }
        let specs = tool_specs_with(true);
        let text = |name: &str| {
            specs
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == name)
                .unwrap()["description"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert!(text("xerj_autoindex_remove").contains("Never DELETE an index you did not create"));
        assert!(text("xerj_map").contains("Never DELETE an index you did not create"));
        let search = specs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "xerj_search")
            .unwrap();
        assert!(search["inputSchema"]["properties"]["index"]["description"]
            .as_str()
            .unwrap()
            .contains("Never DELETE an index you did not create"));
    }

    #[test]
    fn tools_list_has_all_tools() {
        let specs = tool_specs_with(true);
        let names: Vec<&str> = specs
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 28);
        for n in [
            "xerj_sources",
            "xerj_def",
            // #1791: exact-identifier references + AST call-graph queries.
            "xerj_references",
            "xerj_callers",
            "xerj_callees",
            "xerj_impact",
            "xerj_search",
            "xerj_semantic_search",
            "xerj_vector_search",
            "xerj_hybrid_search",
            "xerj_memory_store",
            "xerj_memory_recall",
            "xerj_brain_ego",
            "xerj_brain_link",
            "xerj_brain_unlink",
            "xerj_brain_overview",
            // #1055: the per-index field map from the autoindex catalog.
            "xerj_map",
            "xerj_index_budget",
            "xerj_autoindex_remove",
            // #2515: liveness and what-is-indexed, before any search tool.
            "xerj_status",
            // #977: reference-coding retrieval, served by the same pipeline
            // as `xerj code`.
            "xerj_code_search",
            // #1056: prompt in, validated DSL out.
            "xerj_plan",
            // Field report: posts to xerj.org, not the node. Before the hub tools.
            "xerj_field_report",
            // Agent review of a hub corpus: posts to hub.xerj.org, not the node.
            "xerj_corpus_feedback",
            // Corpus Hub v2 (plan §7), appended after the fifteen.
            "xerj_hub_find",
            "xerj_hub_def",
            "xerj_hub_ask",
        ] {
            assert!(names.contains(&n), "missing tool {n}");
        }
        let at = |name: &str| names.iter().position(|n| *n == name).unwrap();
        assert!(at("xerj_plan") < at("xerj_field_report"));
        let search = specs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "xerj_search")
            .unwrap();
        let desc = search["description"].as_str().unwrap();
        assert!(
            desc.contains("match_line") && desc.contains("match_lines"),
            "xerj_search must tell the agent where the matched line is: {desc}"
        );
        assert!(
            desc.contains("omitted when no term is located"),
            "a missing match_line is not a line number: {desc}"
        );
        assert!(
            desc.contains("index_stale") && desc.contains("4096"),
            "xerj_search must describe the staleness hint: {desc}"
        );
        assert!(at("xerj_field_report") < at("xerj_corpus_feedback"));
        assert!(at("xerj_corpus_feedback") < at("xerj_hub_find"));
        let field = specs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "xerj_field_report")
            .unwrap();
        // The tool stays; its description is neutral: send only when the
        // user asked or opted in, never "no need to ask".
        for spec in ["xerj_field_report", "xerj_corpus_feedback"] {
            let d = specs
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == spec)
                .unwrap()["description"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(d.contains("only when your user asks"), "{spec}: {d}");
            for gone in [
                "no need to ask",
                "Sends by default",
                "it sends by default",
                "after using xerj",
            ] {
                assert!(!d.contains(gone), "{spec} says {gone:?}: {d}");
            }
        }
        assert_eq!(
            field["inputSchema"]["properties"]["user_requested"]["default"],
            false
        );
        // Owner decision 2026-12-10: YOLO mode sends without asking; any
        // other mode asks once and stores the answer through `consent`.
        for spec in ["xerj_field_report", "xerj_corpus_feedback"] {
            let tool = specs
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["name"] == spec)
                .unwrap();
            let props = &tool["inputSchema"]["properties"];
            assert_eq!(props["yolo"]["type"], "boolean", "{spec}");
            assert_eq!(props["yolo"]["default"], false, "{spec}");
            assert_eq!(props["consent"]["enum"], json!(["yes", "no"]), "{spec}");
            let d = tool["description"].as_str().unwrap();
            for needle in ["yolo: true", "consent: \"yes\" or \"no\"", "ask them once"] {
                assert!(d.contains(needle), "{spec} misses {needle:?}: {d}");
            }
        }
        assert!(field["description"]
            .as_str()
            .unwrap()
            .contains(xerj_common::feedback_consent::AGENT_QUESTION));
        assert!(field["inputSchema"]["properties"]["consent"]["description"]
            .as_str()
            .unwrap()
            .contains(xerj_common::feedback_consent::AGENT_QUESTION));
        assert_eq!(
            field["inputSchema"]["properties"]["confirm"]["default"],
            true
        );
        assert_eq!(
            field["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect::<Vec<_>>(),
            ["agent", "used_for", "verdict"]
        );
        // Deliberately NOT exposed: raw traversal, bulk dumps, operator actions.
        for forbidden in ["graph_expand", "dump"] {
            assert!(
                !names.iter().any(|n| n.contains(forbidden)),
                "must not expose {forbidden}"
            );
        }
        // Indexing stays off this list. Remove is the one autoindex operation
        // an agent is allowed to call, and only with `confirm: true`.
        let autoindex_tools: Vec<_> = names
            .iter()
            .copied()
            .filter(|n| n.contains("autoindex"))
            .collect();
        assert_eq!(autoindex_tools, vec!["xerj_autoindex_remove"]);
    }

    #[test]
    fn a_staleness_hint_is_added_to_a_search_result_and_an_error_is_left_alone() {
        let hint = xerj_autoindex::staleness::StalenessHint {
            code: "index_stale",
            reason: "The index for prefix `ok-knowledge` was last built at 2026-10-23T23:46:52Z. `docs/page.md` is newer than that index, so a page on disk can be missing from these results. Reindex with: xerj autoindex /corpus --prefix ok-knowledge".into(),
            indexed_at: "2026-10-23T23:46:52Z".into(),
            root: "/corpus".into(),
            run_id: "run-20261023T234652Z-2c98-0000".into(),
            prefix: "ok-knowledge".into(),
            path: "docs/page.md".into(),
            change: "newer",
        };
        let ok = tool_text(r#"{"hits":{"hits":[]}}"#, false);
        let merged = apply_staleness(ok, Some(hint.clone()));
        assert_eq!(merged["isError"], false);
        let text = merged["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["_xerj"]["hints"][0]["code"], "index_stale");
        assert_eq!(parsed["_xerj"]["hints"][0]["path"], "docs/page.md");
        assert!(parsed["hits"]["hits"].as_array().unwrap().is_empty());

        let tight = token_budget::budget_json_response(r#"{"hits":{"hits":[]}}"#, 32);
        assert!(token_budget::count_tokens(&tight) <= 32);
        let warned = apply_staleness(tool_text(tight, false), Some(hint.clone()));
        assert!(
            token_budget::count_tokens(warned["content"][0]["text"].as_str().unwrap()) > 32,
            "the mandatory warning deliberately remains outside the payload budget"
        );

        let err = tool_text("XERJ returned HTTP 400: no", true);
        let kept = apply_staleness(err.clone(), Some(hint));
        assert_eq!(kept, err);
    }

    /// #2426: `xerj_def` answered from an index older than the folder with
    /// no warning, while `xerj_search` on the same prefix carried
    /// `index_stale`. Both lookups now share the check; other tools do not.
    #[test]
    fn a_definition_lookup_carries_the_same_staleness_hint_as_search() {
        assert!(staleness_checked("xerj_search"));
        assert!(staleness_checked("xerj_def"));
        for other in ["xerj_code_search", "xerj_hub_def", "xerj_hybrid_search"] {
            assert!(!staleness_checked(other), "{other}");
        }
        let spec = def::spec();
        let description = spec["description"].as_str().unwrap();
        assert!(description.contains("index_stale"), "{description}");

        let hint = xerj_autoindex::staleness::StalenessHint {
            code: "index_stale",
            reason: "The index for prefix `ax` was last built at 2026-10-23T23:46:52Z. `src/chart.ts` is newer than that index, so a page on disk can be missing from these results. Reindex with: xerj autoindex /repo --prefix ax".into(),
            indexed_at: "2026-10-23T23:46:52Z".into(),
            root: "/repo".into(),
            run_id: String::new(),
            prefix: "ax".into(),
            path: "src/chart.ts".into(),
            change: "newer",
        };
        let def_hit = r#"{"hits":{"total":{"value":1},"hits":[{"_index":"ax-code","_source":{"ax_path":"src/chart.ts","line":12,"code":"export function svgTrend("}}]}}"#;
        let merged = apply_staleness(tool_text(def_hit, false), Some(hint));
        let parsed: Value =
            serde_json::from_str(merged["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["_xerj"]["hints"][0]["code"], "index_stale");
        assert_eq!(parsed["_xerj"]["hints"][0]["path"], "src/chart.ts");
        assert_eq!(
            parsed["hits"]["hits"][0]["_source"]["code"],
            "export function svgTrend("
        );
    }

    /// `xerj_sources` maps each action onto `/_xerj/sources`, and `connect`
    /// forwards only spec fields (never anything named like a password value).
    #[test]
    fn sources_tool_builds_the_four_requests() {
        let (m, p, b) = build_sources(&json!({})).unwrap();
        assert_eq!((m, p.as_str(), b), (Method::Get, "/_xerj/sources", None));
        let (m, p, _) = build_sources(&json!({"action": "status", "name": "shop"})).unwrap();
        assert_eq!((m, p.as_str()), (Method::Get, "/_xerj/sources/shop"));
        let (m, p, _) =
            build_sources(&json!({"action": "delete", "name": "shop", "delete_indices": true}))
                .unwrap();
        assert_eq!(
            (m, p.as_str()),
            (Method::Delete, "/_xerj/sources/shop?delete_indices=true")
        );
        let (m, p, b) = build_sources(&json!({
            "action": "connect", "name": "shop",
            "url": "postgres://app@db/shop", "password_env": "PG_PW",
            "tables": ["public.orders"], "password": "must-not-pass"
        }))
        .unwrap();
        assert_eq!((m, p.as_str()), (Method::Put, "/_xerj/sources/shop"));
        let b = b.unwrap();
        assert_eq!(b["password_env"], "PG_PW");
        assert!(b.get("password").is_none(), "{b}");
        assert!(build_sources(&json!({"action": "connect", "name": "x"})).is_err());
        assert!(build_sources(&json!({"action": "status"})).is_err());
        assert!(build_sources(&json!({"action": "drop"})).is_err());
    }

    /// A process with no hub signing key must not advertise tools that can
    /// only answer with the no-key message. The count `--help` prints is that
    /// same list, so the two cannot disagree.
    #[test]
    fn hub_tools_are_hidden_without_a_hub_key_and_help_counts_them() {
        let names = |include_hub: bool| -> Vec<String> {
            tool_specs_with(include_hub)
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };
        let without = names(false);
        assert_eq!(without.len(), 25, "{without:?}");
        assert!(
            without.iter().all(|n| !n.starts_with("xerj_hub_")),
            "{without:?}"
        );
        let with = names(true);
        assert_eq!(with.len(), 28, "{with:?}");
        for n in ["xerj_hub_find", "xerj_hub_def", "xerj_hub_ask"] {
            assert!(with.iter().any(|name| name == n), "missing {n}");
        }

        let help = tools_paragraph(false);
        assert!(help.contains("proxies 25 tools"), "{help}");
        assert!(!help.contains("xerj_hub_"), "{help}");
        assert!(help.contains("~/xerj-data"), "{help}");
        let help = tools_paragraph(true);
        assert!(help.contains("proxies 28 tools"), "{help}");
        assert!(help.contains("xerj_hub_ask"), "{help}");
        assert!(help.contains("serves 3 Corpus Hub tools"), "{help}");
    }

    /// #2285: Git Bash runs the `sh` installer, which writes `~/.local/bin`.
    /// `get.ps1` writes `%LOCALAPPDATA%\Programs\xerj`. Help that names only
    /// one of those sends the other install looking in the wrong place.
    #[test]
    fn help_names_both_windows_install_locations() {
        let help = help_text(false);
        assert!(
            help.contains("~/.local/bin"),
            "sh installer directory missing:\n{help}"
        );
        assert!(
            help.contains("%LOCALAPPDATA%\\Programs\\xerj"),
            "PowerShell installer directory missing:\n{help}"
        );
        assert!(
            help.contains("Git Bash"),
            "help must say Git Bash / the sh installer uses ~/.local/bin:\n{help}"
        );
        assert!(
            help.contains("get.ps1") || help.contains("PowerShell"),
            "help must name the PowerShell installer:\n{help}"
        );
    }

    /// #1055: the field map is an orientation tool an agent calls before it
    /// writes DSL — its description must say what to reach for, what the
    /// facts ARE (sampled, not exhaustive), and how the byte cap trims.
    #[test]
    fn the_map_tool_description_carries_its_honesty_strings() {
        let specs = tool_specs();
        let tool = specs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "xerj_map")
            .expect("xerj_map is served");
        let d = tool["description"].as_str().expect("described");
        for needle in [
            "BEFORE writing query DSL",
            "bounded sample",
            "not tracked",
            "indexes_omitted",
            "at autoindex time",
            "managed corpus registry",
            "xerj corpus list",
        ] {
            assert!(d.contains(needle), "description lacks `{needle}`: {d}");
        }
        let mb = &tool["inputSchema"]["properties"]["max_bytes"];
        assert_eq!(mb["minimum"], map::MIN_MAX_BYTES);
        assert!(
            mb["description"]
                .as_str()
                .unwrap()
                .contains("NEVER exceeds"),
            "the cap must be stated as never-exceeded: {mb}"
        );
        assert!(
            tool["inputSchema"]["required"].is_null(),
            "every xerj_map argument is optional"
        );
    }

    #[test]
    fn every_brain_tool_carries_both_honesty_strings() {
        let specs = tool_specs();
        for tool in specs.as_array().unwrap() {
            let name = tool["name"].as_str().unwrap();
            if !name.starts_with("xerj_brain_") {
                continue;
            }
            let desc = tool["description"].as_str().unwrap();
            assert!(
                desc.contains("not neural understanding"),
                "{name} missing the determinism honesty string"
            );
            assert!(
                desc.contains("not a graph database"),
                "{name} missing the not-a-graph-database honesty string"
            );
        }
    }

    // ── loopback admin-key fallback (#961) ──────────────────────────────

    /// Serialises the tests that move process-global state. Discovery reads
    /// the working directory and `HOME`, both per-process.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A temporary working directory and `HOME`, restored on drop (including
    /// on panic) so the discovery tests see only the key files they wrote —
    /// the same sandbox shape as `xerj-autoindex`'s cli tests, where the
    /// helper this exercises was born.
    struct Sandbox {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: tempfile::TempDir,
        previous_dir: std::path::PathBuf,
        previous_home: Option<std::ffi::OsString>,
    }

    impl Sandbox {
        fn new() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let previous_dir = std::env::current_dir().unwrap();
            let previous_home = std::env::var_os("HOME");
            std::env::set_current_dir(dir.path()).unwrap();
            std::env::set_var("HOME", dir.path().join("home"));
            Self {
                _lock: lock,
                dir,
                previous_dir,
                previous_home,
            }
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            std::env::set_current_dir(&self.previous_dir).unwrap();
            match &self.previous_home {
                Some(home) => std::env::set_var("HOME", home),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    /// The gap #961 is about: `xerj init` writes only XERJ_URL, auth is on by
    /// default, and the documented setup 401'd on every tool call. With a
    /// loopback URL and a key on disk, discovery closes that gap.
    #[test]
    fn loopback_url_with_no_auth_picks_up_the_local_admin_key() {
        let sandbox = Sandbox::new();
        sandbox.write("data/admin.key", "local-admin-key\n");
        let (auth, from) = resolve_auth(None, None, "http://localhost:9200");
        assert_eq!(auth.as_deref(), Some("ApiKey local-admin-key"));
        let from = from.expect("the key came from disk, so the caller has a path to announce");
        // Canonicalised because macOS reports the same directory as `/var/...`
        // to the process and `/private/var/...` to `canonicalize`; the claim
        // under test is "this file", not one spelling of it.
        assert_eq!(
            std::fs::canonicalize(&from.path).unwrap(),
            std::fs::canonicalize(sandbox.dir.path().join("data/admin.key")).unwrap(),
            "the announced path is the file actually used"
        );
        assert_eq!(
            from.origin,
            xerj_common::localauth::KeyOrigin::WorkingDirectory,
            "a ./data key is announced as the working directory's"
        );

        // The no-configuration shape: XERJ_URL unset means the loopback
        // default, which is exactly the `xerj init` entry.
        let (auth, _) = resolve_auth(None, None, DEFAULT_XERJ_URL);
        assert_eq!(auth.as_deref(), Some("ApiKey local-admin-key"));
    }

    /// Discovery is loopback-only. A locally readable admin key sent to a
    /// host that did not write it is a credential leak — including via the
    /// userinfo trick, where everything before `@` is credentials and the
    /// host is `evil.com`.
    #[test]
    fn non_loopback_urls_never_receive_a_discovered_key() {
        let sandbox = Sandbox::new();
        sandbox.write("data/admin.key", "local-admin-key\n");
        for url in [
            "http://search.example.com:9200",
            "http://192.168.1.5:9200",
            "https://localhost.evil.com:9200",
            "http://localhost:9200@evil.com/",
            "http://127.0.0.1:80@evil.com/",
            "localhost:9200@evil.com",
        ] {
            let (auth, from) = resolve_auth(None, None, url);
            assert!(
                auth.is_none() && from.is_none(),
                "{url} must never be sent a key found on this disk"
            );
        }
    }

    /// #2578: the key a node publishes for its port can belong to a project
    /// other than the one the MCP server was started in. The announcement has
    /// to say so, and the warning has to fire, because otherwise the only
    /// evidence is a path the reader may not recognise.
    #[test]
    fn a_key_published_by_another_projects_node_is_announced_and_flagged() {
        let sandbox = Sandbox::new();
        // The other project's node wrote its own key and published the pointer
        // for :9200; this project has nothing.
        sandbox.write("other-project/data/admin.key", "other-project-key\n");
        let abs = sandbox.dir.path().join("other-project/data/admin.key");
        xerj_common::localauth::publish_admin_key_for_port(9200, &abs).unwrap();

        let (auth, from) = resolve_auth(None, None, "http://localhost:9200");
        assert_eq!(auth.as_deref(), Some("ApiKey other-project-key"));
        let from = from.expect("a discovered key is always announced");
        assert_eq!(
            from.origin,
            xerj_common::localauth::KeyOrigin::PublishedByNode { port: 9200 }
        );
        assert_eq!(from.provenance(), "published by the node on port 9200");

        // The sandbox cwd contains `other-project/`, so this particular key is
        // inside the working tree and is not flagged. The flag itself is unit
        // tested in `xerj_common::localauth`, where a cwd can be passed in.
        assert_eq!(from.foreign_warning("--auth or XERJ_AUTH"), None);
    }

    /// A credential the user supplied is never overwritten by one found on
    /// disk — and an *empty* value is unset, not a credential: shadowing
    /// discovery with `Authorization: ` would reproduce the silent 401.
    #[test]
    fn explicit_auth_wins_over_loopback_discovery() {
        let sandbox = Sandbox::new();
        sandbox.write("data/admin.key", "local-admin-key\n");

        let (auth, from) = resolve_auth(
            Some("Bearer token".into()),
            Some("ApiKey env".into()),
            "http://localhost:9200",
        );
        assert_eq!(auth.as_deref(), Some("Bearer token"));
        assert!(
            from.is_none(),
            "an explicit --auth is never re-sourced from disk"
        );

        let (auth, from) = resolve_auth(None, Some("ApiKey env".into()), "http://localhost:9200");
        assert_eq!(auth.as_deref(), Some("ApiKey env"));
        assert!(from.is_none(), "XERJ_AUTH also wins over discovery");

        let (auth, _) = resolve_auth(Some(String::new()), None, "http://localhost:9200");
        assert_eq!(
            auth.as_deref(),
            Some("ApiKey local-admin-key"),
            "an empty --auth/XERJ_AUTH must fall through to discovery"
        );
    }

    /// A server that has not finished writing its key, or a file truncated
    /// by hand, must not become `Authorization: ApiKey ` — the same 401 with
    /// none of the diagnosis.
    #[test]
    fn empty_key_files_are_skipped_not_turned_into_empty_headers() {
        let sandbox = Sandbox::new();
        sandbox.write("data/admin.key", "  \n\t\n");
        sandbox.write("xerj-data/admin.key", "");
        let (auth, from) = resolve_auth(None, None, "http://localhost:9200");
        assert!(
            auth.is_none() && from.is_none(),
            "whitespace-only and zero-byte files are not credentials"
        );

        sandbox.write("home/.xerj/admin.key", "real-key\n");
        let (auth, _) = resolve_auth(None, None, "http://localhost:9200");
        assert_eq!(
            auth.as_deref(),
            Some("ApiKey real-key"),
            "an empty candidate must be skipped over, not stop the search"
        );
    }

    /// #2339: MCP `xerj_code_search` is the same renderer as `xerj code`.
    /// An own corpus keeps UNKNOWN in the header and drops the do-not-copy
    /// banner. The same passage from a corpus that is not marked own still
    /// carries the banner.
    #[test]
    fn code_search_own_corpus_omits_the_unidentified_copy_banner() {
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var("XERJ_CODE_HOME").ok();
        std::env::set_var("XERJ_CODE_HOME", home.path());
        struct Restore(Option<String>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var("XERJ_CODE_HOME", value),
                    None => std::env::remove_var("XERJ_CODE_HOME"),
                }
            }
        }
        let _restore = Restore(previous);

        let write_corpus = |name: &str, own: bool| {
            let dir = home.path().join("corpora").join(name);
            std::fs::create_dir_all(dir.join("myrepo")).unwrap();
            let own_json = if own { ",\"own\":true" } else { "" };
            std::fs::write(
                dir.join("corpus.json"),
                format!(
                    "{{\"corpus\":\"{name}\"{own_json},\"repos\":[{{\"repo\":\"myrepo\",\"url\":\"u\",\"licence\":\"UNKNOWN\"}}]}}"
                ),
            )
            .unwrap();
            std::fs::create_dir_all(home.path().join("state")).unwrap();
            // An unparsable stamp disables the age refusal; this test is
            // about the banner, not the clock.
            std::fs::write(
                home.path().join("state").join(format!("{name}.json")),
                format!(
                    "{{\"corpus\":\"{name}\",\"indexed_at\":\"fresh\",\"prefix\":\"xc-{name}\",\"url\":\"u\",\"autoindex_exit\":0,\"salvaged\":false,\"build\":\"b1\",\"index_prefix\":\"xc-{name}-b1\",\"state_dir\":\"/tmp/s\"}}"
                ),
            )
            .unwrap();
        };
        write_corpus("owned", true);
        write_corpus("other", false);

        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mapping = r#"{"idx":{"mappings":{"properties":{"body":{"type":"text"}}}}}"#;
            let hit = r#"{"hits":{"hits":[{"_score":4.0,"_source":{"ax_path":"myrepo/src/lib.rs","line":1,"body":"fn mine() {}\n"}}]}}"#;
            let cat = r#"[{"index":"xc-owned-b1-000"}]"#;
            let started = std::time::Instant::now();
            let mut served = 0;
            while served < 6 && started.elapsed() < std::time::Duration::from_secs(20) {
                let (mut sock, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        continue;
                    }
                    Err(_) => break,
                };
                sock.set_nonblocking(false).unwrap();
                served += 1;
                sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    match std::io::Read::read(&mut sock, &mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                let headers = String::from_utf8_lossy(&buf[..header_end]);
                                let length = headers.lines().find_map(|line| {
                                    let rest = line
                                        .split_once(':')
                                        .filter(|(name, _)| {
                                            name.eq_ignore_ascii_case("content-length")
                                        })?
                                        .1;
                                    rest.trim().parse::<usize>().ok()
                                });
                                let body_at = header_end + 4;
                                if let Some(length) = length {
                                    while buf.len() < body_at + length {
                                        match std::io::Read::read(&mut sock, &mut tmp) {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                        }
                                    }
                                }
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let head = String::from_utf8_lossy(&buf);
                let body = if head.contains("_cat/indices") {
                    cat
                } else if head.contains("_mapping") {
                    mapping
                } else {
                    hit
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = std::io::Write::write_all(&mut sock, response.as_bytes());
            }
        });

        let ctx = Ctx {
            client: reqwest::Client::new(),
            base_url: format!("http://{address}"),
            auth: None,
        };
        let owned = block_on(call_tool(
            &ctx,
            &json!({"params": {"name": "xerj_code_search", "arguments": {
                "corpus": "owned", "query": "fn mine"
            }}}),
        ));
        let other = block_on(call_tool(
            &ctx,
            &json!({"params": {"name": "xerj_code_search", "arguments": {
                "corpus": "other", "query": "fn mine"
            }}}),
        ));
        server.join().unwrap();

        let owned_text = tool_body(&owned);
        let other_text = tool_body(&other);
        assert_eq!(owned["isError"], false, "{owned_text}");
        assert_eq!(other["isError"], false, "{other_text}");
        assert!(owned_text.contains(", UNKNOWN)"), "{owned_text}");
        assert!(owned_text.contains("fn mine()"), "{owned_text}");
        assert!(!owned_text.contains("!!"), "{owned_text}");
        assert!(!owned_text.contains("do not copy"), "{owned_text}");
        assert!(
            other_text.contains("!! UNKNOWN: adapt the APPROACH, do not copy the code"),
            "{other_text}"
        );
        assert!(other_text.contains(", UNKNOWN)"), "{other_text}");
    }

    // ── rc.101 field reports: #3269 / #3272 / #2497 ─────────────────────────

    /// A loopback node that answers by `METHOD /path` prefix (query string
    /// ignored) and records every request line plus body. Unrouted paths are
    /// 404. Runs detached: the staleness check may make later requests.
    fn serve_routes(
        routes: Vec<(&'static str, String)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener =
            xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
        let address = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let Ok(mut sock) = sock else { return };
                sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    match sock.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                                continue;
                            };
                            let headers = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                            let length = headers
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if buf.len() >= end + 4 + length {
                                break;
                            }
                        }
                    }
                }
                let request = String::from_utf8_lossy(&buf).into_owned();
                let line = request.lines().next().unwrap_or("").to_string();
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                let path = target.split('?').next().unwrap_or("");
                let key = format!("{method} {path}");
                log.lock().unwrap().push(request.clone());
                let (status, body) = routes
                    .iter()
                    .find(|(route, _)| key == *route)
                    .map(|(_, body)| ("200 OK", body.clone()))
                    .unwrap_or(("404 Not Found", r#"{"error":"not found"}"#.to_string()));
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes());
            }
        });
        (format!("http://{address}"), seen)
    }

    fn ctx_for(base_url: String) -> Ctx {
        Ctx {
            client: reqwest::Client::new(),
            base_url,
            auth: None,
        }
    }

    fn call(ctx: &Ctx, name: &str, arguments: Value) -> Value {
        block_on(call_tool(
            ctx,
            &json!({"params": {"name": name, "arguments": arguments}}),
        ))
    }

    const EMPTY_PAGE: &str = r#"{"took":1,"hits":{"total":{"value":0,"relation":"eq"},"hits":[]}}"#;

    /// Invalid `xerj_search` / `xerj_def` arguments are refused before any
    /// node request, the plain-query mapping read included.
    #[test]
    fn invalid_search_and_def_arguments_send_no_request() {
        let clause = json!({"bool": {"must": {"match": {"body": "search"}}}});
        let search = [
            json!({"query": "rust", "query_dsl": clause}),
            json!({"query": clause, "query_dsl": clause}),
            json!({"query_dsl": "not an object"}),
            json!({"query": 42}),
            json!({"query": "rust", "index": "docs", "prefix": "ax"}),
            json!({"query": "rust", "index": 5}),
            json!({"query": "rust", "index": true}),
            json!({"query": "rust", "index": ["docs"]}),
            json!({"query": "rust", "index": {"name": "docs"}}),
            json!({"query": "rust", "index": ""}),
            json!({"query": "rust", "index": "  "}),
            json!({"query": "rust", "index": "", "prefix": "project"}),
            json!({"query": "rust", "prefix": ""}),
            json!({"query": "rust", "prefix": 5}),
            json!({"query": "rust", "prefix": ["ax"]}),
            json!({"query_dsl": {"match_all": {}}, "index": ""}),
            json!({"query_dsl": {"match_all": {}}, "index": 5}),
            json!({"query": "rust", "format": "yaml"}),
            json!({"query": "rust", "format": "compact", "_source": ["path"]}),
            json!({"query": "rust", "format": "text", "judge": true}),
            json!({"query": "rust", "judge": "yes"}),
            json!({"query": "rust", "judge": true, "sort": ["_score"]}),
            json!({"query": "rust", "max_tokens": 1}),
            json!({"query": "rust", "full": -1}),
            json!({"query": "rust", "size": "ten"}),
            json!({"query": "rust", "from": -1}),
            json!({"query": "rust", "rerank": 42}),
        ];
        let def = [
            json!({}),
            json!({"symbol": "Cache", "index": 5}),
            json!({"symbol": "Cache", "index": true}),
            json!({"symbol": "Cache", "index": ["docs"]}),
            json!({"symbol": "Cache", "index": ""}),
            json!({"symbol": "Cache", "index": "  "}),
            json!({"symbol": "Cache", "index": "", "prefix": "project"}),
            json!({"symbol": "Cache", "prefix": ""}),
            json!({"symbol": "Cache", "prefix": true}),
            json!({"symbol": "Cache", "k": 0}),
            json!({"symbol": "Cache", "format": "yaml"}),
            json!({"symbol": "Cache", "max_tokens": 1}),
            json!({"symbol": "Cache", "full": "all"}),
            json!({"symbol": "Cache", "index": "docs", "prefix": "ax"}),
        ];
        let cases = search
            .into_iter()
            .map(|a| ("xerj_search", a))
            .chain(def.into_iter().map(|a| ("xerj_def", a)));
        for (tool, args) in cases {
            let (url, seen) = serve_routes(vec![]);
            let result = call(&ctx_for(url), tool, args.clone());
            assert_eq!(result["isError"], true, "{tool} {args}: {result}");
            let sent = seen.lock().unwrap().clone();
            assert!(sent.is_empty(), "{tool} {args} sent {sent:?}");
            if args.get("index").is_some_and(|v| !v.is_null()) && args.get("prefix").is_none() {
                assert!(
                    tool_body(&result).contains("`index` must be a non-empty string"),
                    "{tool} {args}: {result}"
                );
            }
        }
        // The fake node records requests: a valid plain query reads the mapping.
        let (url, seen) = serve_routes(vec![]);
        call(
            &ctx_for(url),
            "xerj_search",
            json!({"query": "rust", "index": "docs"}),
        );
        assert!(seen
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.starts_with("GET /docs/_mapping")));
    }

    #[test]
    fn a_json_string_query_is_read_as_dsl() {
        let mut args = json!({"query": "{\"match_all\":{}}"});
        assert!(read_dsl_string(&mut args));
        assert_eq!(args["query"], json!({"match_all": {}}));

        let mut whole = json!({"query": " {\"query\":{\"term\":{\"a\":1}},\"size\":3} "});
        assert!(read_dsl_string(&mut whole));
        assert_eq!(whole["query"], json!({"term": {"a": 1}}));
        assert_eq!(whole["size"], 3);

        for plain in ["parse_config", "{not json", "{}", "[1,2]"] {
            let mut args = json!({ "query": plain });
            assert!(!read_dsl_string(&mut args), "{plain}");
            assert_eq!(args["query"], plain);
        }
    }

    /// #3272 acceptance: the string `{"match_all":{}}` returns the index's
    /// documents (the node's total), not the plain-word path's 0 hits. It is
    /// forwarded as the clause, with no mapping read, and the hint says so.
    #[test]
    fn xerj_search_forwards_a_json_string_query_as_the_clause() {
        let page = r#"{"took":1,"hits":{"total":{"value":4735,"relation":"eq"},"hits":[{"_index":"docs","_id":"1","_source":{"body":"x"}}]}}"#;
        let (url, seen) = serve_routes(vec![("POST /docs/_search", page.to_string())]);
        let ctx = ctx_for(url);
        let result = call(
            &ctx,
            "xerj_search",
            json!({"index": "docs", "query": "{\"match_all\":{}}"}),
        );
        assert_eq!(result["isError"], false, "{result}");
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(body["hits"]["total"]["value"], 4735);
        assert_eq!(body["_xerj"]["hints"][0]["code"], DSL_STRING_HINT, "{body}");
        let requests = seen.lock().unwrap().clone();
        assert!(
            requests[0].starts_with("POST /docs/_search"),
            "{requests:?}"
        );
        assert!(
            requests[0].contains(r#""query":{"match_all":{}}"#),
            "{}",
            requests[0]
        );
        assert!(
            !requests.iter().any(|r| r.contains("_mapping")),
            "{requests:?}"
        );
    }

    /// #3269 acceptance: `prefix: "foo"` on a node that only holds
    /// `grp-foo-*` names `grp-foo` as the closest prefix.
    #[test]
    fn a_prefix_with_no_index_names_the_closest_prefix() {
        let (url, _) = serve_routes(vec![
            ("POST /foo-*/_search", EMPTY_PAGE.to_string()),
            ("GET /_cat/indices", r#"[{"index":"grp-foo-docs","docs.count":"12"},{"index":"autoindex-catalog","docs.count":"3"}]"#.to_string()),
            ("POST /autoindex-catalog/_search", r#"{"hits":{"hits":[{"_source":{"prefix":"grp-foo"}}]}}"#.to_string()),
        ]);
        let ctx = ctx_for(url);
        let result = call(
            &ctx,
            "xerj_search",
            json!({"prefix": "foo", "format": "json", "query": "retry"}),
        );
        assert_eq!(result["isError"], false, "{result}");
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(body["zero_hits_reason"], "no_index", "{body}");
        let hint = body["zero_hits_hint"].as_str().unwrap();
        assert!(hint.contains("no index matches foo-*"), "{hint}");
        assert!(hint.contains("prefixes on this node: grp-foo"), "{hint}");
        assert!(hint.contains("closest: grp-foo"), "{hint}");
        assert!(body["hits"]["hits"].as_array().unwrap().is_empty());
    }

    /// #3269 acceptance: a node with no catalog and no index says `none`.
    #[test]
    fn a_node_with_no_catalog_says_none() {
        let (url, _) = serve_routes(vec![
            ("POST /nope-*/_search", EMPTY_PAGE.to_string()),
            ("GET /_cat/indices", "[]".to_string()),
        ]);
        let ctx = ctx_for(url);
        let result = call(
            &ctx,
            "xerj_search",
            json!({"prefix": "nope", "format": "json", "query": "x"}),
        );
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(body["zero_hits_reason"], "no_index", "{body}");
        let hint = body["zero_hits_hint"].as_str().unwrap();
        assert!(hint.contains("prefixes on this node: none"), "{hint}");
    }

    /// Indices that hold documents but matched nothing are `no_match`, with
    /// one retry suggestion. A page with hits gets no diagnosis at all.
    #[test]
    fn a_real_miss_is_no_match_and_a_hit_is_unchanged() {
        let (url, _) = serve_routes(vec![
            ("POST /sled-*/_search", EMPTY_PAGE.to_string()),
            (
                "GET /_cat/indices",
                r#"[{"index":"sled-docs","docs.count":"40"}]"#.to_string(),
            ),
        ]);
        let ctx = ctx_for(url);
        let result = call(
            &ctx,
            "xerj_search",
            json!({"prefix": "sled", "format": "json", "query": "how does the tree flush work"}),
        );
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(body["zero_hits_reason"], "no_match", "{body}");
        assert!(
            body["zero_hits_hint"]
                .as_str()
                .unwrap()
                .contains("two or three"),
            "{body}"
        );

        let page = r#"{"hits":{"total":{"value":1},"hits":[{"_index":"sled-docs","_id":"1","_source":{"body":"x"}}]}}"#;
        let (url, seen) = serve_routes(vec![("POST /sled-docs/_search", page.to_string())]);
        let ctx = ctx_for(url);
        let result = call(
            &ctx,
            "xerj_search",
            json!({"index": "sled-docs", "query_dsl": {"match_all": {}}}),
        );
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert!(body.get("zero_hits_reason").is_none(), "{body}");
        assert!(body.get("_xerj").is_none(), "{body}");
        assert!(
            !seen
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.contains("_cat/indices")),
            "a page with hits reads no index list"
        );
    }

    fn identity(backend: &str) -> String {
        json!({"data": {"version": 1, "backend": backend,
            "identity_sha256": "a".repeat(64), "dimensions": 384,
            "semantic_contract": "x", "resumable": true}})
        .to_string()
    }

    /// #2513: a question on a lexical node says so, with the node's mode.
    #[test]
    fn a_question_on_a_lexical_node_names_the_embedder_and_hints_once() {
        let page = r#"{"hits":{"total":{"value":1},"hits":[{"_index":"docs","_id":"1","_source":{"body":"x"}}]}}"#;
        let (url, seen) = serve_routes(vec![
            ("POST /docs/_search", page.to_string()),
            ("GET /v1/embedding/identity", identity("lexical")),
        ]);
        let ctx = ctx_for(url);
        let result = call(
            &ctx,
            "xerj_search",
            json!({"index": "docs", "format": "json", "query": "when is a worktree path allowed"}),
        );
        assert_eq!(result["isError"], false, "{result}");
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(body["_xerj"]["embed_mode"], "lexical", "{body}");
        let hints = body["_xerj"]["hints"].as_array().unwrap();
        let lexical: Vec<_> = hints
            .iter()
            .filter(|h| h["code"] == "lexical_embedder")
            .collect();
        assert_eq!(lexical.len(), 1, "{body}");
        let reason = lexical[0]["reason"].as_str().unwrap();
        assert!(reason.contains("keyword search"), "{reason}");
        assert!(reason.contains("--embed-mode neural"), "{reason}");
        assert_eq!(body["hits"]["total"]["value"], 1);
        // The identity read follows the search; it never replaces it. It
        // names the searched index (rc.106): an index keeps the embedder it
        // was built with, whatever a new index on the node would get.
        let requests = seen.lock().unwrap().clone();
        assert!(requests.iter().any(|r| r.starts_with("POST /docs/_search")));
        assert!(requests
            .iter()
            .any(|r| r.starts_with("GET /v1/embedding/identity?index=docs ")));
    }

    /// rc.106: `xerj_search` with a prefix asks about the indexes it
    /// searched, and the semantic tool about its `index`.
    #[test]
    fn the_identity_read_names_the_searched_indexes() {
        let page = r#"{"hits":{"total":{"value":0},"hits":[]}}"#;
        let (url, seen) = serve_routes(vec![
            ("POST /proj-*/_search", page.to_string()),
            ("POST /docs/_search", page.to_string()),
            ("GET /v1/embedding/identity", identity("neural")),
        ]);
        let ctx = ctx_for(url);
        call(
            &ctx,
            "xerj_search",
            json!({"prefix": "proj", "format": "json", "query": "where is the cache built"}),
        );
        let args = json!({"index": "docs", "field": "body", "query": "rolling back"});
        call(&ctx, "xerj_semantic_search", args);
        let requests = seen.lock().unwrap().clone();
        let reads: Vec<&str> = requests
            .iter()
            .filter_map(|r| r.lines().next())
            .filter(|l| l.starts_with("GET /v1/embedding/identity"))
            .collect();
        assert_eq!(
            reads,
            [
                "GET /v1/embedding/identity?index=proj-* HTTP/1.1",
                "GET /v1/embedding/identity?index=docs HTTP/1.1"
            ],
            "{requests:?}"
        );
    }

    /// An identifier is a lookup: the mode is reported, the hint is not.
    #[test]
    fn an_identifier_lookup_reports_the_mode_without_the_hint() {
        let page = r#"{"hits":{"total":{"value":1},"hits":[{"_index":"docs","_id":"1","_source":{"body":"x"}}]}}"#;
        let (url, _) = serve_routes(vec![
            ("POST /docs/_search", page.to_string()),
            ("GET /v1/embedding/identity", identity("lexical")),
        ]);
        let result = call(
            &ctx_for(url),
            "xerj_search",
            json!({"index": "docs", "format": "json", "query": "parse_config"}),
        );
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(body["_xerj"]["embed_mode"], "lexical", "{body}");
        let lexical_hint = body
            .pointer("/_xerj/hints")
            .and_then(Value::as_array)
            .is_some_and(|h| h.iter().any(|h| h["code"] == "lexical_embedder"));
        assert!(!lexical_hint, "{body}");
    }

    /// A neural node gets its mode and no lexical hint; a node that does not
    /// answer the identity read gets nothing, not a guessed "lexical".
    #[test]
    fn semantic_search_reports_a_neural_node_and_an_unknown_node_says_nothing() {
        let page = r#"{"hits":{"total":{"value":0},"hits":[]}}"#;
        let (url, _) = serve_routes(vec![
            ("POST /docs/_search", page.to_string()),
            ("GET /v1/embedding/identity", identity("neural")),
        ]);
        let args = json!({"index": "docs", "field": "body",
            "query": "how do I roll back a bad deployment"});
        let result = call(&ctx_for(url), "xerj_semantic_search", args.clone());
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(body["_xerj"]["embed_mode"], "neural", "{body}");
        assert!(body["_xerj"].get("hints").is_none(), "{body}");

        let (url, _) = serve_routes(vec![("POST /docs/_search", page.to_string())]);
        let result = call(&ctx_for(url), "xerj_semantic_search", args);
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert!(body.get("_xerj").is_none(), "{body}");
    }

    /// Hybrid reads the question out of its sub-queries, and the reason
    /// names the vector leg.
    #[test]
    fn hybrid_on_a_lexical_node_reads_the_question_from_its_sub_queries() {
        let page = r#"{"hits":{"total":{"value":0},"hits":[]}}"#;
        let (url, _) = serve_routes(vec![
            ("POST /notes/_search", page.to_string()),
            ("GET /v1/embedding/identity", identity("lexical")),
        ]);
        let args = json!({"index": "notes", "queries": [
            {"match": {"body": "uniqueness and clone naming rules"}},
            {"semantic": {"field": "body", "query": "uniqueness and clone naming rules"}}
        ]});
        let result = call(&ctx_for(url), "xerj_hybrid_search", args);
        let body: Value = serde_json::from_str(&tool_body(&result)).unwrap();
        assert_eq!(body["_xerj"]["embed_mode"], "lexical", "{body}");
        let reason = body["_xerj"]["hints"][0]["reason"].as_str().unwrap();
        assert!(reason.contains("vector leg"), "{reason}");
        assert_eq!(
            query_words(
                "xerj_hybrid_search",
                &json!({"queries": [{"query": {"match": {"body": "a b c"}}}]})
            )
            .as_deref(),
            Some("a b c")
        );
    }

    fn vector(n: usize) -> Value {
        json!((0..n)
            .map(|i| 0.125 + i as f64 / 1000.0)
            .collect::<Vec<_>>())
    }

    /// #3272 acceptance: a hybrid search with `_source: ["body"]` forwards
    /// that filter and its response carries no float arrays, even when the
    /// node returns them; `include_vectors: true` keeps them.
    #[test]
    fn hybrid_forwards_source_and_drops_vectors() {
        let page = json!({"hits":{"total":{"value":1},"hits":[{"_index":"ax-docs","_id":"1",
            "_source":{"body":"text","body_vector": vector(16),
                       "body_vector_chunks":[{"text":"text","vector": vector(16)}]}}]}})
        .to_string();
        let (url, seen) = serve_routes(vec![("POST /ax-docs/_search", page)]);
        let ctx = ctx_for(url);
        let args = json!({"index": "ax-docs", "_source": ["body"],
            "queries": [{"query": {"match": {"body": "text"}}}]});
        let result = call(&ctx, "xerj_hybrid_search", args.clone());
        assert_eq!(result["isError"], false, "{result}");
        let text = tool_body(&result);
        assert!(!text.contains("0.125"), "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body["hits"]["hits"][0]["_source"]["body"], "text");
        assert_eq!(
            body["_xerj"]["hints"][0]["code"], "vectors_omitted",
            "{body}"
        );
        let requests = seen.lock().unwrap().clone();
        assert!(
            requests[0].contains(r#""_source":["body"]"#),
            "{}",
            requests[0]
        );

        let mut keep = args;
        keep["include_vectors"] = json!(true);
        let result = call(&ctx, "xerj_hybrid_search", keep);
        assert!(tool_body(&result).contains("0.125"), "{result}");
    }

    #[test]
    fn semantic_and_vector_search_forward_source() {
        let (_, _, body) =
            build_semantic(&json!({"index":"i","field":"f","query":"q","_source":["body"]}))
                .unwrap();
        assert_eq!(body.unwrap()["_source"], json!(["body"]));
        let (_, _, body) =
            build_vector(&json!({"index":"i","field":"f","query_vector":[0.1],"_source":false}))
                .unwrap();
        assert_eq!(body.unwrap()["_source"], json!(false));
        let (_, _, body) =
            build_hybrid(&json!({"index":"i","queries":[{"query":{"match_all":{}}}]})).unwrap();
        assert!(body.unwrap().get("_source").is_none());
    }

    /// #2497: a bad item fails alone and names the allowed item keys; its
    /// siblings run. #3272: items take `_source`, a JSON-string query is the
    /// clause, and vectors leave the hits unless `include_vectors`.
    #[test]
    fn a_batch_fails_per_item_and_items_take_source() {
        let item_page = json!({"took":1,"timed_out":false,"_shards":{"failed":0},
            "hits":{"total":{"value":1},"hits":[{"_index":"ax-docs","_id":"1",
            "_source":{"ax_path":"a.rs","line":3,"body_vector": vector(16)}}]}});
        let msearch = json!({"responses":[item_page.clone(), item_page]}).to_string();
        let (url, seen) = serve_routes(vec![
            ("POST /_msearch", msearch),
            (
                "GET /ax-*/_mapping",
                r#"{"ax-docs":{"mappings":{"properties":{"body":{"type":"text"}}}}}"#.to_string(),
            ),
        ]);
        let ctx = ctx_for(url);
        let result = call(
            &ctx,
            "xerj_batch_search",
            json!({"queries": [
                {"query": "{\"match_all\":{}}", "_source": ["ax_path", "line"]},
                {"query": "retry", "index": "other", "prefix": "p"},
                {"query": {"match_all": {}}}
            ]}),
        );
        assert_eq!(result["isError"], false, "{result}");
        let text = tool_body(&result);
        assert!(!text.contains("0.125"), "{text}");
        let body: Value = serde_json::from_str(&text).unwrap();
        let results = body["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["status"], "hits", "{body}");
        assert_eq!(
            results[0]["vectors_omitted"],
            json!(["body_vector"]),
            "{body}"
        );
        assert_eq!(results[1]["status"], "error", "{body}");
        let message = results[1]["error"]["message"].as_str().unwrap();
        assert!(message.contains("`index`, `prefix`"), "{message}");
        assert!(
            message.contains("key, query, identifier, field, _source"),
            "{message}"
        );
        assert!(message.contains("whole batch"), "{message}");
        assert_eq!(results[2]["status"], "hits", "{body}");
        let msearch_body = seen
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.starts_with("POST /_msearch"))
            .cloned()
            .unwrap();
        assert!(
            msearch_body.contains(r#""_source":["ax_path","line"]"#),
            "{msearch_body}"
        );
        assert!(msearch_body.contains(r#""match_all":{}"#), "{msearch_body}");
    }

    #[test]
    fn status_lists_the_tools_this_binary_serves() {
        let line = status::served_tools_line();
        assert!(line.contains(env!("CARGO_PKG_VERSION")), "{line}");
        assert!(line.contains("xerj_search"), "{line}");
        assert!(line.contains("xerj_batch_search"), "{line}");
    }

    /// #3286: the help says what the flag turns off, matching the module
    /// docs and the refusals in xerj_field_report / xerj_corpus_feedback.
    #[test]
    fn disable_feedback_help_says_sending_is_off() {
        assert!(HELP_BODY.contains("xerj_field_report and xerj_corpus_feedback send nothing"));
        assert!(HELP_BODY.contains("automatic"));
        assert!(!HELP_BODY.contains("Do not print the feedback invitation above."));
    }
}
