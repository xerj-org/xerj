# mathlib-declarations

A corpus pack of user-facing Mathlib declarations: name, kind, module,
source path, type signature, and docstring. Built from the oleans of
mathlib `02a839bc624a28155c9f37ede1e7945c955633f4` (Lean `v4.37.0-rc1`).
The extractor is `scripts/mathlib-index/extract.sh`. It does not recompile
Mathlib.

Mathlib is Apache-2.0. The pack carries that licence on every record.

```sh
bash scripts/mathlib-index/extract.sh
xerj corpus build mathlib-declarations \
  --recipe tools/packs/mathlib-declarations/recipe.toml
xerj corpus add mathlib-declarations \
  --from ~/.xerj-code/builds/mathlib-declarations/pack/mathlib-declarations
xerj corpus index mathlib-declarations
xerj code mathlib-declarations "Pythagorean theorem"
```

Counts from a real build live in `pack-stats.json` after that build, and
in the run report. This file does not repeat a number the build has not
written down.

A missing record directory is a failed build. `extract.sh` is what creates
`scripts/mathlib-index/out/records`. Pointing the recipe at a path that is
not a directory exits non-zero and writes no pack.
