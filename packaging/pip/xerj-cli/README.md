# xerj-cli

One-line Python (`uvx` / `pipx` / `pip`) binary shim for [XERJ](https://xerj.org) —
the unified local-first search engine and MCP server for AI agents.

## Usage

```bash
# Run XERJ MCP stdio server with zero global install
uvx xerj-cli mcp
# or
pipx run xerj-cli mcp

# Or install the CLI
pip install xerj-cli
xerj --version
xerj --insecure --data-dir ~/xerj-data
xerj autoindex /path/to/repo --prefix myrepo
```

## How it works

1. Detects your OS and CPU architecture (`Darwin`/`Linux`/`Windows`, `arm64`/`x86_64`).
2. Downloads `SHA256SUMS` and the matching release archive from GitHub Releases.
3. Verifies the archive SHA-256 before extracting `xerj` (refuses to run on mismatch).
4. Caches the verified binary in your user cache directory and forwards `argv`, `stdin`, `stdout`, and `stderr` directly to `xerj`.

## Environment variables

| Variable | Purpose |
| --- | --- |
| `XERJ_VERSION` | Override release version (default: `1.0.0-rc.107`) |
| `XERJ_RELEASE_BASE_URL` | Mirror base URL for release assets and `SHA256SUMS` |
| `XERJ_CACHE_DIR` | Override binary cache directory |
| `XERJ_LIBC` | `musl` (default) or `gnu` on Linux |
| `XERJ_BIN` | Skip download and execute an existing local `xerj` binary |
