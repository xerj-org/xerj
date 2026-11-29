# Contributing to XERJ

Thanks for your interest in XERJ — an Elasticsearch-wire-compatible search, vector, and log engine written in Rust. Contributions of all kinds are welcome: bug reports, documentation, tests, and code.

By contributing, you agree that your contributions will be licensed under the project's [Apache License 2.0](./LICENSE).

## If you are an AI coding agent (or running one)

A large share of this project's readers are coding agents that hit a XERJ defect while working in *someone else's* codebase, patch around it locally, and move on — so the fix is lost. [`.github/AI_CONTRIBUTIONS.md`](./.github/AI_CONTRIBUTIONS.md) is written directly to those agents: when to open an issue, when to open a pull request, when to open nothing, and how to state provenance so a reviewer knows what was verified and what was assumed.

The engineering bar there is the same one in this file. What it adds is disclosure (say an agent wrote it; no `Co-Authored-By` trailers in this repo) and accountability (a human account signs the CLA and answers for the change). If you review pull requests here, read it too — it is what agents are being told, and it is what you can hold them to.

## Prerequisites

- **Rust** (stable). Install via [rustup](https://rustup.rs/). The workspace uses the Rust 2021 edition.
- **Node.js** (v20+) — only needed to run the benchmark tooling under `demo/playbooks`.
- A POSIX-ish environment (Linux/macOS). XERJ builds to a single native binary.

The Cargo workspace lives in the [`engine/`](./engine) directory — run all `cargo` commands from there.

## Building

```bash
cd engine
cargo build --release -p xerj-server      # the server binary
cargo build --release                     # everything
```

Run the server locally (insecure = no TLS, no auth; listens on
`http://127.0.0.1:9200` — the default bind is loopback, and `--insecure` on a
non-loopback bind refuses to start):

```bash
./target/release/xerj --data-dir ./data --insecure
```

## Testing

```bash
cd engine
cargo test                                # unit + integration tests
cargo test -p xerj-engine --test integration
```

Many tests start fake nodes on `127.0.0.1`, so they need loopback networking. In a
sandbox that denies binding `127.0.0.1`, those tests fail with a message that says
so. A new test that binds an ephemeral loopback port should wrap the bind in
`xerj_common::loopback_test::expect_loopback`.

CI runs the tests with `cargo test --profile ci-test` (optimised, with unwinding
panics). A plain debug `cargo test` passes too. In a debug build, the ES-compat
handlers need more than tokio's 2 MiB default worker stack, so a test that
serves the router in process builds its runtime with
`thread_stack_size(4 * 1024 * 1024)`, the server's own size, instead of using
`#[tokio::test]`.

One test, `xerj-mcp`'s `loopback_proxy`, connects to `127.0.0.2`. Linux routes
all of `127.0.0.0/8` to loopback. Stock macOS configures only `127.0.0.1`, so the
test fails and names the fix: `sudo ifconfig lo0 alias 127.0.0.2 up`.

### ES-YAML conformance suite (required)

XERJ's compatibility contract is the Elasticsearch REST API YAML test suite based on ES 8.13. **CI requires 0 failed cases — there is no "known failures" list.** The runner reports passed, failed, and skipped cases separately; skipped cases do not fail the gate, and the total changes as cases are added. If a test expects one response and XERJ returns another, XERJ is wrong; fix the engine, not the test.

```bash
cd engine
# Start XERJ in a scratch data dir first:
target/release/xerj --insecure --data-dir /tmp/xerj-test &

# Run the full suite:
cargo run -p es-yaml-runner -- --dir tests/es-compat-yaml/yaml

# Or a single suite / file:
cargo run -p es-yaml-runner -- --dir tests/es-compat-yaml/yaml/search
cargo run -p es-yaml-runner -- --file tests/es-compat-yaml/yaml/bulk/10_basic.yml --verbose
```

Run the full suite before opening a PR. A test that was passing yesterday and fails today is a P0 regression.

### Security gates (CI runs both on every PR)

```bash
# Dependency advisories. A RUSTSEC *vulnerability* fails CI; unmaintained /
# unsound / yanked warnings are printed and do not.
cargo install cargo-audit --locked
cd engine && cargo audit

# Fuzz harnesses over the parsers an unauthenticated request reaches
# (ES query DSL, query_string, date math, SQL, Painless).
rustup toolchain install nightly
cargo install cargo-fuzz --locked
bash .github/scripts/fuzz-smoke.sh          # what CI runs, ~20s per target
FUZZ_SECONDS=3600 bash .github/scripts/fuzz-smoke.sh   # a real campaign
```

If you touch a parser that takes bytes off the wire, run the fuzz script before
opening the PR — it is cheap, and the first thing it ever ran found an
unauthenticated crash. See [`engine/fuzz/README.md`](./engine/fuzz/README.md)
for how to add a target; seeds go in `engine/fuzz/seeds/<target>/` and CI picks
new targets up automatically.

## Code style

- Format with `cargo fmt` and keep `cargo clippy` clean (`cargo clippy --all-targets -- -D warnings`). CI enforces both.
- Start threads through `xerj_common::thread_spawn` (`try_spawn`, `spawn_with_retry`, `try_spawn_or_defer`, `scope`, `map_on_threads`), not `std::thread`. The release build is `panic = "abort"`, and a std spawn that cannot get a thread or its signal stack kills the whole node (#1122). `engine/clippy.toml` turns the std spawns into a clippy error; test code is exempt.
- Match the style, naming, and comment density of the surrounding code.
- Comments should explain constraints and non-obvious *why*, not narrate the code.

## Reference-coding (required for non-trivial subsystem work)

Most of what XERJ does — merge policy, WAL recovery and crash safety, HNSW graph construction, compaction, postings layout — has been solved before, in public, by projects that hit the edge cases first. **Before writing a non-trivial implementation in one of these areas, read how at least one peer project solved it, and cite `file:line` in your PR description for anything you relied on.** Reviewers will ask.

Two rules bind regardless of how you do the reading:

- **Retrieved code is evidence, not authority.** A passage shows how *that* project solved the problem under *its* constraints, which are not automatically ours. Adapt and attribute; do not paste.
- **Check the licence first.** XERJ is Apache-2.0. Some relevant projects are not compatible with copying — Sonic is GPL, and Elasticsearch is AGPL/SSPL/Elastic-licensed. You may study the *approach*, but their code must not land here. For Elasticsearch there is a second reason: XERJ states publicly that it shares no code with ES, and that has to stay true — read it for wire-protocol semantics, never for implementation. When in doubt, write your own implementation from the design, or ask in the PR.

If you use an AI coding assistant, this step is where it earns its keep: retrieving the real implementation is far more reliable than letting the model re-derive an algorithm across retry loops. Maintainers dogfood XERJ itself for this — reference repositories are indexed locally and retrieved with the `xerj code` / `xerj corpus` subcommands documented in [`tools/xerj-code/`](tools/xerj-code/). Pinned, licence-reviewed definitions of the corpora we use are in [`tools/xerj-code/hub/`](tools/xerj-code/hub/), so `xerj corpus add --from hub/<name>.json` gives you the same commits we read. That setup is convenience, not a requirement for contributing; reading the upstream source directly satisfies the same rule.

## Git workflow

Every non-trivial change lands on a task-named branch, gets a commit with a body explaining the motivation (and before/after benchmark numbers for perf work), and is fast-forwarded into `main`. The git history is the project's engineering log.

```bash
git checkout main && git pull
git checkout -b <type>/<short-slug>        # e.g. perf/shard-wal, fix/merge-hang
# ...edit, build, test...
git commit                                 # detailed body: motivation, what changed, trade-offs
git push origin <type>/<short-slug>        # open a PR against main
```

**Commit bodies should include:** motivation, what changed, before/after benchmark numbers (for perf), known trade-offs, and pointers to the files a future contributor needs. Do not force-push to `main`, and don't `git commit --amend` a commit that's already been pushed.

## Pull requests

For non-trivial changes, use the repository's [contribution review protocol](./docs/CONTRIBUTION_REVIEW.md) before submission. It covers stateful changes, recovery behavior, legacy data, feature-gated CI, deterministic tests, and evidence for performance or resource claims.

Before opening a PR, please make sure:

- [ ] `cargo build --release` succeeds.
- [ ] `cargo test`, `cargo fmt --check`, and `cargo clippy -D warnings` pass.
- [ ] The ES-YAML conformance suite still passes (no new failures).
- [ ] New ES-compatible behavior has a matching YAML test (add one under `engine/tests/es-compat-yaml/yaml/` if none exists).
- [ ] Docs are updated if you changed user-facing behavior.
- [ ] If an AI agent wrote the change, the PR body says so and separates what was verified from what was assumed (see [`.github/AI_CONTRIBUTIONS.md`](./.github/AI_CONTRIBUTIONS.md)).

The [pull request template](./.github/PULL_REQUEST_TEMPLATE.md) prompts you for this checklist.

## Benchmarks

Performance claims must be reproducible. The head-to-head-vs-Elasticsearch harness lives under [`demo/playbooks`](./demo/playbooks):

```bash
XERJ_DISABLE_QUERY_CACHE=1 ./engine/target/release/xerj --data-dir ./bench-data --insecure &
node demo/playbooks/bench-matrix.mjs --docs 100k,1m --clients 1,8 --knn --mixed
```

XERJ caches whole search responses by default, so a repeated identical query is
answered from memory instead of being executed (#3020: 0.70 ms cached against
7.80 ms executed). `request_cache=false` does not turn that cache off. Start
the node with `XERJ_DISABLE_QUERY_CACHE=1`, or send only unique queries, for any
latency you publish. `xerj_query_cache_hits` on `/v1/metrics` counts the
responses the cache served, per index, summed over the indexes open now (a
deleted index's hits are gone). `bench-matrix.mjs` reads it before and after
each timed section and the [`scripts/bench`](./scripts/bench) repros print it;
it should be 0.

Read latencies are measured with a lean keep-alive HTTP client applied identically to both engines (see the methodology note the harness emits). If your change touches a hot path, include before/after numbers in the commit body.

## Reporting bugs and requesting features

Use the GitHub issue templates:

- **Bug report** — include the version, OS, reproduction steps, and (importantly) whether the behavior is an Elasticsearch wire-compatibility divergence.
- **Feature request** — describe the use case and, where relevant, the corresponding Elasticsearch behavior.

Search existing issues before filing — `gh search issues --repo xerj-org/xerj "<terms>"` covers open and closed ones. One issue per defect: two defects in one issue means one of them gets fixed and the issue gets closed with the other still live. If you are filing on behalf of an agent's finding, the required contents are spelled out in [`.github/AI_CONTRIBUTIONS.md`](./.github/AI_CONTRIBUTIONS.md).

Please do **not** open public issues for security vulnerabilities — see [SECURITY.md](./SECURITY.md) for private disclosure.

## Code of Conduct

This project follows the [Contributor Covenant](./CODE_OF_CONDUCT.md). By participating, you are expected to uphold it.
