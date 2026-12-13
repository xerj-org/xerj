# Release Workflow Template: Sigstore Cosign Signing + Release Scorecard (`#1794`, `#1802`)

`deploy/workflows/release-cosign-scorecard.yml` is the complete, drop-in
replacement for `.github/workflows/release.yml` that adds:

1. **Keyless Sigstore Cosign signing (`#1794`)**:
   - Grants `id-token: write` and `attestations: write` on the `release` job only
     (least privilege — matrix `build` jobs remain untouched).
   - Installs Cosign via `sigstore/cosign-installer@v3`.
   - Signs `dist/SHA256SUMS` and every release archive (`dist/*.tar.gz`,
     `dist/*.zip`, `dist/*.deb`) with `cosign sign-blob --yes --bundle <file>.sigstore.json <file>`
     and attaches all `*.sigstore.json` bundles to the GitHub Release.
2. **SLSA build provenance attestation (`#1794`)**:
   - Runs `actions/attest-build-provenance@v2` over `dist/*.tar.gz`,
     `dist/*.zip`, `dist/*.deb`, and `dist/SHA256SUMS`.
3. **Release-pinned accuracy, speed, and cost scorecard (`#1802`)**:
   - Runs `python3 scripts/release/gen_scorecard.py --version "${GITHUB_REF_NAME}" --out-md dist/RELEASE_SCORECARD.md --out-json dist/RELEASE_SCORECARD.json`,
     writes `.sha256` companions so `SHA256SUMS` covers them, and uploads both
     files to the GitHub Release.
4. **Timeout guard compliance (`#770`)**:
   - Every job declares `timeout-minutes` (`build: 75`, `release: 20`, both <= 90).

## Activation (requires GitHub `workflow` OAuth scope)

Because automated agent / bot tokens intentionally do not hold the GitHub
`workflow` OAuth scope, this workflow file is staged here rather than pushed
directly to `.github/workflows/release.yml`.

A maintainer with `workflow` scope activates it in one step:

```sh
cp deploy/workflows/release-cosign-scorecard.yml .github/workflows/release.yml
python3 .github/scripts/workflow-timeout-guard.py
git add .github/workflows/release.yml
git commit -m "ci(release): enable Cosign OIDC signing, SLSA provenance, and release scorecard (#1794, #1802)"
```

Verify the staged template at any time:

```sh
python3 .github/scripts/workflow-timeout-guard.py --dir deploy/workflows
```
