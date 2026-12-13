# Packaging and listings

Files that MCP catalogues, package managers, and agent tools read to find and
install XERJ. New listings should use this description:

> XERJ: the search engine for AI agents. A new way for AI to search for
> data: one local Rust binary that indexes your code, docs, specs and logs,
> plus Corpus Hub packs, and returns cited answers.

## One-line installs

| Channel | Command | Source in repo |
| --- | --- | --- |
| Shell installer (macOS / Linux / Git Bash) | `curl -fsSL https://xerj.org/get \| sh` | `landing/get` |
| Homebrew (macOS arm64/x64 & Linux arm64/x64) | `brew install xerj-org/tap/xerj` (or directly: `brew install --formula https://raw.githubusercontent.com/xerj-org/xerj/main/packaging/homebrew/xerj.rb`) | [`homebrew/xerj.rb`](homebrew/xerj.rb) |
| npm / npx binary shim | `npx @xerj/cli mcp` or `npm install -g @xerj/cli` | [`npm/xerj-cli/`](npm/xerj-cli/) |
| Python (`uvx` / `pipx` / `pip`) binary shim | `uvx xerj-cli mcp`, `pipx run xerj-cli mcp`, or `pip install xerj-cli` | [`pip/xerj-cli/`](pip/xerj-cli/) |
| Claude Code plugin marketplace | `claude plugin marketplace add xerj-org/xerj` | [`/.claude-plugin/marketplace.json`](../.claude-plugin/marketplace.json) |
| Docker MCP Catalog (stdio container) | `docker run -i --rm -e XERJ_URL=http://host.docker.internal:9200 xerj-mcp` | [`docker-mcp/Dockerfile`](docker-mcp/Dockerfile) |

Every package-manager shim (`@xerj/cli`, `xerj-cli`) downloads the matching
GitHub Release archive for the host OS/CPU, verifies its SHA-256 against the
release `SHA256SUMS` before extracting, caches the verified binary locally, and
forwards `argv`, `stdin`, `stdout`, and `stderr` directly to `xerj` (including
`xerj mcp` over stdio).

## Registry and connector manifests

| File | Read by | Notes |
| --- | --- | --- |
| [`/server.json`](../server.json) | Official MCP Registry (`registry.modelcontextprotocol.io`), VS Code / GitHub MCP gallery, PulseMCP | Namespace `io.github.xerj-org/xerj`. Points at the deterministic `.mcpb` bundle attached to `mcpb-v<version>`. |
| [`mcpb/manifest.json`](mcpb/manifest.json), [`mcpb/xerj-mcp.sh`](mcpb/xerj-mcp.sh) | MCP Bundle clients (Claude Desktop and others), Smithery | MCPB spec 0.3 manifest and launcher; `scripts/mcp/build_mcpb.py` fills in the version and tool list. |
| [`docker-mcp/Dockerfile`](docker-mcp/Dockerfile) | Docker MCP Catalog (`docker/mcp-registry`) | Runs `xerj mcp` over stdio from the published musl binary verified against its `.sha256`. |
| [`/.claude-plugin/marketplace.json`](../.claude-plugin/marketplace.json) and [`/plugins/xerj`](../plugins/xerj) | Claude Code, Anthropic's directory portal, cursor.directory plugins | Ships `xerj` and `xerj-knowledge` plugins pointing at `xerj mcp`. |
| [`/glama.json`](../glama.json) | Glama | Claims the listing for the `xerj-org` maintainer (`https://glama.ai/mcp/schemas/server.json`). |
| [`homebrew/xerj.rb`](homebrew/xerj.rb) | Homebrew (`brew install`) | Regenerated from release `SHA256SUMS` via `scripts/release/gen_homebrew_formula.py`. |
| [`npm/xerj-cli/`](npm/xerj-cli/) | npm / npx (`@xerj/cli`) | Zero-dependency Node.js binary shim with SHA-256 verification (`node --test packaging/npm/xerj-cli/test/*.cjs`). |
| [`pip/xerj-cli/`](pip/xerj-cli/) | PyPI / `uvx` / `pipx` (`xerj-cli`) | Stdlib-only Python binary shim with SHA-256 verification (`python3 -m unittest discover -s packaging/pip/xerj-cli/tests`). |

## Syncing manifests and formula for a release

### Automated MCP Registry publish (GitHub Actions)

[`.github/workflows/mcp-registry-publish.yml`](../.github/workflows/mcp-registry-publish.yml)
runs automatically on every published `v*` release (and supports manual
`workflow_dispatch` with `tag` and optional `dry_run: true`). It downloads the
five release binaries + `SHA256SUMS`, builds `xerj-mcp-<version>.mcpb` via
`scripts/mcp/build_mcpb.py`, verifies its SHA-256, syncs and validates all
manifests with `scripts/mcp/sync_registry_manifests.py`, uploads the bundle to
`mcpb-v<version>`, and publishes via `mcp-publisher login github-oidc &&
mcp-publisher publish`.

### Manual sync and verification

```bash
V=1.0.0-rc.107

# 1. Build the deterministic .mcpb bundle from v$V release assets
python3 scripts/mcp/build_mcpb.py --tag v$V --out dist

# 2. Atomically sync and schema-validate server.json, mcpb/manifest.json,
#    .claude-plugin/marketplace.json, glama.json, and docker-mcp/Dockerfile
python3 scripts/mcp/sync_registry_manifests.py \
  --tag v$V \
  --sha256sums dist/SHA256SUMS \
  --mcpb-file dist/xerj-mcp-$V.mcpb

# 3. Verify all manifests are consistent and schema-valid
python3 scripts/mcp/sync_registry_manifests.py --check --tag v$V --mcpb-file dist/xerj-mcp-$V.mcpb

# 4. Regenerate and syntax-check the Homebrew formula from SHA256SUMS
python3 scripts/release/gen_homebrew_formula.py --tag v$V --sha256sums dist/SHA256SUMS
ruby -c packaging/homebrew/xerj.rb

# 5. Publish the bundle and register with the official MCP Registry
gh release create mcpb-v$V dist/xerj-mcp-$V.mcpb -R xerj-org/xerj
mcp-publisher validate
mcp-publisher login github     # or `mcp-publisher login github-oidc` in GitHub Actions
mcp-publisher publish
```

Full registry publish, verification, Smithery, and DNS namespace instructions:
[`deploy/mcp-registry/README.md`](../deploy/mcp-registry/README.md).
