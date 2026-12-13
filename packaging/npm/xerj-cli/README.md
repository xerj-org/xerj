# @xerj/cli

One-line npm binary shim for [XERJ](https://xerj.org) — the unified local-first
search engine and MCP server for AI agents.

## Usage

```bash
# Run the XERJ MCP stdio server directly via npx
npx @xerj/cli mcp

# Or install globally
npm install -g @xerj/cli
xerj --version
xerj --insecure --data-dir ~/xerj-data
xerj autoindex /path/to/repo --prefix myrepo
```

## How it works

1. Detects your OS and CPU architecture (`darwin`/`linux`/`win32`, `arm64`/`x64`).
2. Downloads `SHA256SUMS` and the matching release archive from GitHub Releases.
3. Verifies the archive SHA-256 before extracting `xerj` (refuses to run on mismatch).
4. Caches the verified binary locally and forwards `argv`, `stdin`, `stdout`, and `stderr` directly to `xerj`.

## Environment variables

| Variable | Purpose |
| --- | --- |
| `XERJ_VERSION` | Override release version (default: package version) |
| `XERJ_RELEASE_BASE_URL` | Mirror base URL for release assets and `SHA256SUMS` |
| `XERJ_CACHE_DIR` | Override binary cache directory |
| `XERJ_LIBC` | `musl` (default) or `gnu` on Linux |
| `XERJ_BIN` | Skip download and execute an existing local `xerj` binary |
| `XERJ_SKIP_POSTINSTALL` | Set to `1` to skip download during `npm install` |
| `XERJ_STRICT_POSTINSTALL` | Set to `1` to fail `npm install` on network errors |
