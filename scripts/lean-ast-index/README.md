# Lean 4 AST and elaborated-signature indexer

Extracts, for each Lean declaration:

- source syntax: kind, attributes (`simp`, `stacks`, `wikidata`, …),
  docstring, imports, and spans
- kernel `Expr`: conclusion head, type skeleton (universe parameters and
  binder names normalized), binder signatures, typeclass constraints,
  direct `Expr.getUsedConstants`, `collectAxioms`, and a `sorryAx` flag

It also builds the MSC 2020 taxonomy and the Lean Reservoir package
catalog into `tools/packs/lean-structural-index/` for `xerj corpus build`.

The Lean file is `Extract.lean`. It runs as `lean --run` (it does not
need a separate `lake build` of the executable). Mathlib is a Lake
dependency pinned in `lakefile.toml`.

## Reproduce the Mathlib extract

```sh
cd scripts/lean-ast-index
# toolchain is lean-toolchain (v4.37.0-rc.1 matches the pin)
lake update          # clones mathlib; its post-update hook fetches oleans
lake exe cache get   # no-op when the hook already decompressed them
lake env lean --run Extract.lean \
  --module Mathlib.Geometry.Euclidean.Angle.Unoriented.RightAngle \
  --module Mathlib.Topology.Spectral.Basic \
  --module Mathlib.RingTheory.LocalRing.ResidueField.Defs \
  --src .lake/packages/mathlib \
  --out /tmp/mathlib-decls.jsonl
```

`--under Mathlib --out-dir <dir> --no-syntax` imports `Mathlib` once and
writes one JSONL per module. A later `merge_attrs.py` fills `@[simp]`,
`@[stacks]`, and `@[wikidata]` from the sources. The full run's JSONL is
8750 files and 385823 declarations (8.2 GB) and is not committed.
`build_scale_pack.py` writes the compact shards under
`tools/packs/lean-structural-index/data/scale/`.

A fixture that does not need Mathlib:

```sh
lean --run Extract.lean \
  --elaborate fixtures/Sample.lean \
  --module-name Fixture.Sample \
  --out /tmp/sample.jsonl
```

`fixtures/Sample.extracted.jsonl` is the output of that command.
`Toy.toy_sorry` uses `sorryAx`, `Toy.toy_refl` has typeclass `ToyGroup`,
and `Toy.toyDouble_zero` has attribute `simp`.

## Assemble the pack

```sh
python3 -m lean_ast_index assemble \
  --csv /path/to/MSC_2020.csv \
  --tex /path/to/MSC_2020.tex \
  --manifest /path/to/manifest.json \
  --decls /tmp/mathlib-decls.jsonl \
  --pack-dir ../../tools/packs/lean-structural-index \
  --toolchain leanprover/lean4:v4.37.0-rc1 \
  --mathlib-rev ea064f7f72334cc02af2bd7c0e61b8bdb9826e10
python3 -m unittest tests.test_index
```

The committed provenance already records the CSV sha256, the manifest
sha256, and the extract. Re-running `assemble` rewrites `data/`.

Structural lookup without xerj:

```sh
python3 -m lean_ast_index query \
  --index ../../tools/packs/lean-structural-index/provenance/inverted-index.json \
  --head Iff --typeclass InnerProductSpace --typeclass NormedAddTorsor
```
