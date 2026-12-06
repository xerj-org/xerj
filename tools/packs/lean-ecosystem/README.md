# lean-ecosystem

Declaration records from four active Lean 4 formalizations, plus Mathlib's
`Archive/` and `Counterexamples/` at the same pin the Mathlib census uses.
This pack does not index the Mathlib library proper.

Pins, toolchains, and licences live in
[`scripts/lean-ecosystem/pins.json`](../../scripts/lean-ecosystem/pins.json).
Every upstream `LICENSE` in those checkouts is Apache-2.0. The pack
redistributes names, signatures, docstrings, and blueprint tags, not
`.olean` files.

## Shard layout

`shards/<project>/<module>.jsonl` holds every declaration from one Lean
module. `recipe.toml` lists one `dir` source per file. `xerj corpus add`
writes one `records.jsonl` per source slug, so `xerj code`'s cap of two hits
per source file applies per module. A single `records.jsonl` for the whole
pack would make every literature query return two hits.

## Extraction

A project is entirely `extraction_method: "olean"` or entirely `"source"`.

`olean` means `lake exe cache get` finished in under 90 seconds, `lake build
<lib>:elabArts` produced the project's oleans, and
[`DumpDecls.lean`](../../scripts/lean-ecosystem/DumpDecls.lean) read the
environment. `has_sorry` is `sorryAx` in `collectAxioms`. The kernel stores
`lemma` and `theorem` as one object, so the surface keyword is the token on
the source line at the declaration range the environment recorded. Generated
siblings (`casesOn`, `recOn`, `congr_simp`, `noConfusion`, …) and constants
with no source line are dropped.

`source` means that path did not complete. `has_sorry` is the identifier
`sorry` or `sorryAx` in the body after `:=` or `where`, outside comments and
strings. `private` declarations are omitted. Mathlib's sparse checkout has no
`Cache/Main.lean`, so `lake exe cache get` cannot run there; Archive and
Counterexamples stay on the source path.

Blueprint `\lean{...}`, `\leanok`, and `\uses{...}` tags are read from
`blueprint/**/*.tex` and from `*.lean` (Prime Number Theorem+ keeps the
commands in the Lean files). A tag is attached to a declaration when the
name matches, or when the short name occurs on exactly one declaration.

## Rebuild

```sh
python3 scripts/lean-ecosystem/extract.py --src /path/to/clones
xerj corpus build lean-ecosystem --recipe tools/packs/lean-ecosystem/recipe.toml
xerj corpus add lean-ecosystem --from "$XERJ_CODE_HOME/builds/lean-ecosystem/pack/lean-ecosystem"
xerj corpus index lean-ecosystem
xerj code lean-ecosystem "Fermat's Last Theorem" -k 10
```

The clones are not in this repository. `extract.py` checks each checkout's
`HEAD`, `lean-toolchain`, and `LICENSE` against `pins.json` and exits before
writing shards if any of them disagree.

To read oleans for one checkout that has already been built:

```sh
python3 scripts/lean-ecosystem/run_olean.py \
  --clone /path/to/pfr \
  --imports PFR PFRPalomar.Challenge PFRPalomar.Solution \
  --prefixes PFR PFRPalomar
```

## Negative control

A recipe whose `dir` source does not exist must fail the build and must not
leave a pack to index:

```sh
# recipe path = "no-such-records", name = lean-eco-missing
xerj corpus build lean-eco-missing --recipe /tmp/bad-recipe.toml
# exit status is non-zero and no pack directory is created
xerj corpus add lean-eco-missing --from "$XERJ_CODE_HOME/builds/lean-eco-missing/pack/lean-eco-missing"
# exit status is non-zero; the corpus directory is not created
```

`scripts/lean-ecosystem/test_lean_ecosystem.py` runs that pair, including the
`corpus add` after a failed build.
