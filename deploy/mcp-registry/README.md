# Listing XERJ on the official MCP Registry

`server.json` at the repo root describes XERJ for
[registry.modelcontextprotocol.io](https://registry.modelcontextprotocol.io) as
`io.github.xerj-org/xerj`. The official MCP Registry entry points at a
deterministic cross-platform **MCP Bundle** (`.mcpb`) attached to the
`mcpb-v<version>` GitHub Release. MCP clients that install from the registry
(Claude Desktop, VS Code / GitHub MCP gallery, PulseMCP, and others) download
that bundle, verify its `fileSha256`, and run `xerj mcp`.

## One-line CLI installs

Users and agents can install or invoke `xerj` (including `xerj mcp`) through
any of these channels:

```sh
# Shell installer (macOS, Linux, Git Bash)
curl -fsSL https://xerj.org/get | sh

# Homebrew (macOS arm64/x64, Linux arm64/x64)
brew install xerj-org/tap/xerj

# npm / npx binary shim (verifies SHA256SUMS before running)
npx @xerj/cli mcp

# Python uvx / pipx binary shim (verifies SHA256SUMS before running)
uvx xerj-cli mcp
pipx run xerj-cli mcp
```

## Bundle inputs and manifest sync

| File | Role |
|---|---|
| `packaging/mcpb/manifest.json` | MCPB manifest (spec 0.3); version is synced with `sync_registry_manifests.py` and tool list is filled at build time from `landing/docs/agents/schemas/mcp-tools.json` |
| `packaging/mcpb/xerj-mcp.sh` | Launcher: picks the macOS/Linux binary for this CPU and runs `xerj mcp` |
| `scripts/mcp/build_mcpb.py` | Builds deterministic `dist/xerj-mcp-<version>.mcpb` from the five release archives |
| `scripts/mcp/sync_registry_manifests.py` | Atomically syncs and validates `server.json`, `packaging/mcpb/manifest.json`, `.claude-plugin/marketplace.json`, `glama.json`, and `packaging/docker-mcp/Dockerfile` |
| `deploy/mcp-registry/mcp-registry-publish.yml (copy to `.github/workflows/mcp-registry-publish.yml` with a token that has `workflow` scope)` | Automated release workflow: builds `.mcpb`, verifies SHA-256, syncs `server.json`, uploads `mcpb-v<version>`, and publishes via GitHub OIDC |

The bundle holds the five release binaries (macOS arm64/x86_64, Linux
arm64/x86_64 musl, Windows x86_64), ~185 MB. Entries are sorted and timestamped
at a fixed date (`2020-01-01`), so the same release inputs give identical bytes
and SHA-256. The registry asset URL must contain `mcp`, which is why the file
is `xerj-mcp-<version>.mcpb`.

The bundle runs the MCP server only. It proxies to a running XERJ node
(`xerj --insecure --data-dir ~/xerj-data`); clients set `XERJ_URL` (default
`http://localhost:9200`). Corpus Hub tools work without a running node.

## Automated publishing (GitHub Actions + OIDC)

[`deploy/mcp-registry/mcp-registry-publish.yml (copy to `.github/workflows/mcp-registry-publish.yml` with a token that has `workflow` scope)`](../../deploy/mcp-registry/mcp-registry-publish.yml (copy to `.github/workflows/mcp-registry-publish.yml` with a token that has `workflow` scope))
triggers automatically when a `v*` GitHub Release is published, or on demand
via `workflow_dispatch`:

```sh
# Dry-run build + schema validation without publishing
gh workflow run mcp-registry-publish.yml -R xerj-org/xerj -f tag=v1.0.0-rc.107 -f dry_run=true

# Publish a release to the official MCP Registry via GitHub OIDC
gh workflow run mcp-registry-publish.yml -R xerj-org/xerj -f tag=v1.0.0-rc.107 -f dry_run=false
```

The workflow requests `permissions: { contents: write, id-token: write }`, runs
with `timeout-minutes: 15`, verifies the `.mcpb` SHA-256 against `server.json`,
runs `mcp-publisher validate`, uploads the bundle to `mcpb-v<version>`, and
publishes with `mcp-publisher login github-oidc && mcp-publisher publish`.

## Manual publish and verify

`mcp-publisher login github` uses GitHub device flow. `xerj-org` is a GitHub
**user** account, not an organization, so `io.github.xerj-org/*` is that
account's personal namespace: sign in as `xerj-org` when approving the device
code.

```sh
V=1.0.0-rc.107
gh release download v$V -R xerj-org/xerj -D dist/mcpb-in \
  -p '*apple-darwin.tar.gz' -p '*linux-musl.tar.gz' \
  -p '*x86_64-pc-windows-msvc.zip' -p '*.sha256' -p 'SHA256SUMS'

python3 scripts/mcp/build_mcpb.py --tag v$V --assets dist/mcpb-in --out dist
python3 scripts/mcp/sync_registry_manifests.py \
  --tag v$V \
  --sha256sums dist/mcpb-in/SHA256SUMS \
  --mcpb-file dist/xerj-mcp-$V.mcpb
python3 scripts/mcp/sync_registry_manifests.py --check --tag v$V --mcpb-file dist/xerj-mcp-$V.mcpb

gh release create mcpb-v$V dist/xerj-mcp-$V.mcpb -R xerj-org/xerj \
  --title "MCPB bundle v$V" --notes "Deterministic MCPB bundle of the v$V binary."

# Install mcp-publisher (or: brew install mcp-publisher)
curl -fsSL "https://github.com/modelcontextprotocol/registry/releases/latest/download/mcp-publisher_$(uname -s | tr '[:upper:]' '[:lower:]')_$(uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/').tar.gz" | tar xz mcp-publisher

./mcp-publisher validate
./mcp-publisher login github     # device flow: open github.com/login/device as xerj-org
./mcp-publisher publish

# Verify the published registry entry
curl -fsSL "https://registry.modelcontextprotocol.io/v0.1/servers?search=io.github.xerj-org/xerj" | jq .
```

Commit the synced manifests afterwards so the repository matches what the
registry holds. Each registry version is immutable; publish a new one per
release.

## Optional: `org.xerj/xerj` via DNS instead of GitHub

To publish under the domain namespace, change `name` to `org.xerj/xerj`, then:

```sh
openssl genpkey -algorithm Ed25519 -out mcp-key.pem      # keep private, never commit
echo "xerj.org. IN TXT \"v=MCPv1; k=ed25519; p=$(openssl pkey -in mcp-key.pem -pubout -outform DER | tail -c 32 | base64)\""
# add that TXT record on the apex xerj.org (not a subdomain), wait for DNS, then:
./mcp-publisher login dns --domain xerj.org --private-key "$(openssl pkey -in mcp-key.pem -noout -text | grep -A3 priv: | tail -n +2 | tr -d ' :\n')"
./mcp-publisher publish
```

## Other directories

- **Smithery** (`smithery mcp publish dist/xerj-mcp-<version>.mcpb -n xerj-org/xerj`):
  its CLI currently rejects a bundle whose manifest lists `tools`
  ([smithery-ai/cli#787](https://github.com/smithery-ai/cli/issues/787)). Build a
  separate copy with `scripts/mcp/build_mcpb.py --tag v<version> --omit-tools --out dist/smithery`
  for it. Do not upload that copy as the registry asset, because its hash differs.
- **Glama** reads `glama.json` at the repo root to assign maintainers.
- **Claude Code / Cursor** read `.claude-plugin/marketplace.json`.
- **Docker MCP Catalog** builds `packaging/docker-mcp/Dockerfile`.
