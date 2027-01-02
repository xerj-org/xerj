# Releasing XERJ (Current Process via `xerj-team`)

> **Important:** Do **not** push version tags (`v*`) to `xerj-org/xerj` to trigger GitHub Actions builds. `xerj-org/xerj` GitHub Actions cannot be used for release builds (and its public `release.yml` still references retired `macos-14` runners). All GitHub Actions cross-platform release builds run under **`xerj-team`** (`xerj-team/xerj-release`).

---

## Architecture of a Release

Every XERJ release combines:

1. **Windows + macOS binaries (4 targets)** — compiled on GitHub Actions in **`xerj-team/xerj-release`** (`.github/workflows/release.yml`, using `macos-15` + `windows-latest`):
   - `aarch64-apple-darwin` (`.tar.gz` + `.sha256`)
   - `x86_64-apple-darwin` (`.tar.gz` + `.sha256`)
   - `x86_64-pc-windows-msvc` (`.zip` + `.sha256`)
   - `aarch64-pc-windows-msvc` (`.zip` + `.sha256`)
2. **Linux binaries + `.deb` packages (4 targets + 2 `.deb`)** — compiled on Linux build hosts (or Linux CI) from the exact same release commit:
   - `x86_64-unknown-linux-gnu` (`.tar.gz`, `.deb`, `.sha256`)
   - `x86_64-unknown-linux-musl` (`.tar.gz`, `.sha256`)
   - `aarch64-unknown-linux-gnu` (`.tar.gz`, `.deb`, `.sha256`)
   - `aarch64-unknown-linux-musl` (`.tar.gz`, `.sha256`)
3. **Frozen MCP schema + combined checksums:**
   - `mcp-tools-<version>.json` + `.sha256` (generated from the release binary via `scripts/mcp-schema-check.sh --release --write`)
   - `SHA256SUMS` (generated via `scripts/release-sha256sums.sh --dir dist`)
4. **Private `/_facts` model binary/bundle (when cutting from the private release tree):**
   - Public `xerj-org/xerj` builds carry all public crates. When shipping the `/_facts` Query-1.5 binary & model bundle, cut the `xerj-team/xerj-release` mirror branch from the private release tree that includes `xerj-facts` / `xerj-pagedir`.

---

## Step-by-Step Release Procedure

### 1. Pre-Release Gates (on the release PR branch in `xerj-org/xerj`)

Run and verify every gate locally before cutting the version:

```bash
cd engine
cargo fmt --all -- --check
cargo build --release -j 20 -p xerj-server
cargo test -j 20 -p xerj-common --lib xccode::render
cargo test -j 20 -p xerj-autoindex --lib -- search:: def:: init:: remove::
cargo test -j 20 -p xerj-mcp
cd ..
python3 .github/scripts/workflow-timeout-guard.py
XERJ_BIN=engine/target/release/xerj bash scripts/mcp-schema-check.sh
```

Run the **ES-YAML conformance gate** (**0 failed** required):

```bash
XERJ_AUTO_NEURAL=0 engine/target/release/xerj --detach --insecure --embed-mode lexical --data-dir /tmp/xerj-gate --port 19577
engine/target/release/es-yaml-runner --url http://127.0.0.1:19577 --dir engine/tests/es-compat-yaml/yaml
```

Run the **default 16-harness × 10-use-case release matrix gate** (verifies all 16 coding-agent harnesses' MCP/rules/hooks + [LeanT](https://leant.org) vs Fixed MEATL vs Legacy CLI vs Raw JSON savings + P2 live memory safety):

```bash
XERJ_AUTO_NEURAL=0 python3 scripts/bench/harness-eval/run_release_matrix.py \
  --bin engine/target/release/xerj \
  --out scripts/bench/harness-eval/results/release-16harness-10uc-matrix.json
```

Run the matrix on a quiet machine: its stale-index check has a 50 ms deadline and misses it under load.

(Legacy 6-harness check `scripts/bench/harness-eval/verify_all_harnesses.py` remains available too.)

Run the **real-agent token gate (release blocker, rc.108 and later)**. Release only when it shows an improvement over the previous release; the rules are in [`scripts/bench/agent-gate/README.md`](../scripts/bench/agent-gate/README.md):

```bash
cd scripts/bench/agent-gate
python3 agent_gate.py setup  --dir $G --arm prev=/path/previous/xerj --arm new=/path/candidate/xerj
python3 agent_gate.py run    --dir $G --reps 2 --agents claude:haiku,claude:sonnet,claude:opus
python3 agent_gate.py run    --dir $G --reps 2 --agents agy:gemini-4-neon-medium,opencode:opencode/deepseek-v4.1-flash-free
python3 agent_gate.py judge  --dir $G --batches 4     # grade blind, then:
python3 agent_gate.py report --dir $G --join --prev prev --new new   # must exit 0
```

And the OpenCode task suite on the previous release and the candidate (`plain` against `default_init`):

```bash
python3 scripts/bench/harness-eval/run_harness_eval.py --bin /path/candidate/xerj --out-dir /tmp/harness-eval
```

Put the gate's table in the release notes, losses included.

### 2. Version Bump Commit (Public Repo PR)

Match the `v1.0.0-rc.106` cut:

```bash
VER="1.0.0-rc.107"
perl -0777 -i -pe 's/^version = "[^"]*"/version = "'"$VER"'"/m' engine/Cargo.toml
(cd engine && cargo update --workspace --offline)
git grep -l "V1\.0\.0-RC\.106" landing/docs/ | xargs -r sed -i "s/V1\.0\.0-RC\.106/V${VER^^}/g"
# Update CHANGELOG.md with verified release notes & benchmark numbers
git add engine/Cargo.toml engine/Cargo.lock CHANGELOG.md landing/docs/
git commit -m "release: v${VER}"
git push origin HEAD:<release-branch>
```

### 3. Build macOS + Windows via `xerj-team/xerj-release` GitHub Actions

Keep `.github/workflows/` in `xerj-team/xerj-release` untouched so `macos-15` + `windows-latest` runs cleanly (and requires no `workflow` PAT scope):

```bash
VER="1.0.0-rc.107"
git clone --depth 2 --branch build-rc107-winmac https://github.com/xerj-team/xerj-release.git /tmp/xerj-release-sync
cd /tmp/xerj-release-sync
git checkout -b "build-rc107-option-a-winmac"

# Overlay the verified release tree while preserving xerj-team/xerj-release's .github/workflows/
rsync -a --delete \
  --exclude='.git' \
  --exclude='.github/workflows' \
  --exclude='engine/target' \
  /path/to/verified-release-tree/ ./

git add -A
git commit -m "build mirror: ${VER} Windows + macOS (macos-15 + windows-latest)"
git push origin HEAD:build-rc107-option-a-winmac
git tag -f -a "v${VER}" -m "XERJ v${VER} (xerj-team build mirror)"
git push --force origin "refs/tags/v${VER}"
```

Verify all 4 build jobs (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`) succeed under `https://github.com/xerj-team/xerj-release/actions`.

> Note: Inside `xerj-team/xerj-release`, the downstream `Publish GitHub Release` job expects the Linux `x86_64-unknown-linux-gnu` tarball to generate `mcp-tools-<ver>.json` and will fail harmlessly after all 4 macOS/Windows artifacts have already been uploaded. Download the 4 artifacts from the run and combine them with the 4 Linux targets below.

### 4. Stage Linux Targets + Assemble & Publish Final Release

1. Build Linux targets (`x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-gnu`, `aarch64-unknown-linux-musl`) with `JEMALLOC_SYS_WITH_LG_PAGE=16` on `aarch64` targets and package `.deb` via `scripts/build-deb.sh`.
2. Download the 4 macOS + Windows artifacts from the `xerj-team/xerj-release` Actions run into `dist/`.
3. Generate the frozen release MCP schema from the `x86_64-unknown-linux-gnu` binary:
   ```bash
   XERJ_BIN=dist/xerj-${VER}-x86_64-unknown-linux-gnu/xerj bash scripts/mcp-schema-check.sh --release --write
   cp "landing/docs/agents/schemas/mcp-tools-${VER}.json" dist/
   (cd dist && sha256sum "mcp-tools-${VER}.json" > "mcp-tools-${VER}.json.sha256")
   ```
4. Build and verify combined local checksums before uploading:
   ```bash
   bash scripts/release-sha256sums.sh --dir dist
   (cd dist && sha256sum -c SHA256SUMS)
   ```
5. Merge the release PR into `xerj-org/xerj` `main`, create the annotated `v${VER}` tag on the merge commit, and upload all verified `dist/*` assets (plus the model bundle if shipping `/_facts`) to the GitHub Release.
6. After upload, verify the **published** GitHub Release artifacts end to end (`scripts/verify-release.sh` downloads from the release tag and runs a host-native smoke search; it takes `<tag>`, not `--dir`):
   ```bash
   bash scripts/verify-release.sh "v${VER}"   # e.g. v1.0.0-rc.108 (add --verify-cosign when Cosign bundles ship)
   ```
