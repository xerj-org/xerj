# lean-structural-index

Lean 4 declaration records (source syntax plus elaborated kernel
`Expr` signatures), the MSC 2020 taxonomy, and the public Lean Reservoir
catalog. Built with `xerj corpus build` from [recipe.toml](./recipe.toml).
Counts below are from the runs recorded in [pack-stats.json](./pack-stats.json)
and `provenance/`.

| What | Count |
|---|---|
| MSC 2020 codes from `msc2020.org/MSC_2020.csv` | 6603 |
| …top-level `NN-XX` / three-digit / five-digit / hyphen | 63 / 534 / 5503 / 503 |
| Reservoir packages (`manifest.json` bundled 2026-11-30T20:53:09Z) | 969 |
| …keyword-tagged with an MSC branch / math-related | 22 / 198 |
| Elaborated declarations (3 Mathlib modules) | 70 |
| Envelopes and records after `xerj corpus build` | 7733 → 7733 |
| Pack hash shards / index-time source files | 64 / 161 |
| `xerj corpus build` wall | 1.146 s |
| `xerj corpus index` wall (`xerj-done`) | 3.0 s |

The MSC file and the MSC 2020 TeX from the same site contain the same
6603 codes (`tex_csv_equal` in `provenance/msc.json`). The prose on
msc2020.org says 529 three-digit and 6022 five-digit classes; those two
sentences do not match the CSV or the TeX, so the pack follows the files.

## What is indexed

Declaration rows come from `scripts/lean-ast-index/` run against Mathlib
`ea064f7f72334cc02af2bd7c0e61b8bdb9826e10` (Lean `v4.37.0-rc1`) with
`lake exe cache get` oleans already on disk. The extractor wall for the
three modules was 2025 ms:

| Module | Declarations | Syntax nodes |
|---|---|---|
| `Mathlib.Geometry.Euclidean.Angle.Unoriented.RightAngle` | 54 | 54 |
| `Mathlib.Topology.Spectral.Basic` | 11 | 2 |
| `Mathlib.RingTheory.LocalRing.ResidueField.Defs` | 5 | 3 |

`EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two`
is in the first module. Its elaborated conclusion head is `Iff`. Its
typeclass binders are `NormedAddCommGroup`, `InnerProductSpace`,
`MetricSpace`, and `NormedAddTorsor`. `collectAxioms` reported
`Classical.choice`, `Quot.sound`, and `propext`. `uses_sorry` is false.
The source excerpt begins with the docstring “Pythagorean theorem”.

`SpectralSpace` carries the source attribute `stacks`. `IsLocalRing.ResidueField`
carries `wikidata`. A local fixture under `scripts/lean-ast-index/fixtures/`
checks `simp`, a typeclass binder, and `sorryAx`; it is not part of this pack.

This is not a full Mathlib index. The Reservoir rows are the public Lean 4
package list and the queue for later `.olean` extraction.

## Shard keys

`xerj code` keeps at most two hits per source file. `xerj corpus add`
writes one `records.jsonl` per recipe source, so the source slug is the
index-time shard:

- `msc-NN` — one two-digit MSC branch and every sub-branch under it
- `d-<msc>-<module>-<part>` — at most two declarations from one module
- `res-00` … `res-0f` — Reservoir packages, `sha256(id)` mod 16
- `ixh-` / `ixt-` / `ixp-` — inverted postings by conclusion head,
  typeclass, and constant-pair fingerprint, two postings lists per file

`emit.shards = 64` is the pack format’s hash bucketing. `corpus add`
recombines those files per source.

Module → MSC is a longest-prefix table in
`scripts/lean-ast-index/lean_ast_index/msc_map.py`, not a classification
Mathlib publishes. The Pythagorean module matches
`Mathlib.Geometry.Euclidean` → `51`.

## Build and query

```sh
xerj corpus build lean-structural-index \
  --recipe tools/packs/lean-structural-index/recipe.toml
xerj corpus add lean-structural-index \
  --from "$XERJ_CODE_HOME/builds/lean-structural-index/pack/lean-structural-index"
xerj corpus index lean-structural-index
xerj code lean-structural-index "51A05"
```

Measured with `xerj v1.0.0-rc.105` against a local `--insecure` node
(`-k 5 --json` unless noted):

| Query | Wall | Top hit |
|---|---|---|
| `dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two` | 29 ms | that theorem (1 hit) |
| `Pythagorean theorem iff angle` | 179 ms | the norm-add form of the same statement; the dist form is 3rd |
| `51-XX Geometry` | 32 ms | `51-XX Geometry` |
| `51A05` | 23 ms | `51A05 General theory of linear incidence geometry…` (1 hit) |
| `leanprover-community mathlib` | 33 ms | `mathlib` |
| `SpectralSpace stacks 08YG` | 164 ms | `SpectralSpace` |
| `ResidueField wikidata Q7315530` | 160 ms | `IsLocalRing.ResidueField` |

The inverted index in `provenance/inverted-index.json` returns the
Pythagorean declaration from its conclusion head, typeclass set, and
constant-pair fingerprint without using the declaration name as the
lookup key. `python3 -m unittest` in `scripts/lean-ast-index` checks that.

## Licences

MSC 2020 text is CC-BY-NC-SA-4.0 (Mathematical Reviews and zbMATH). The
CSV is copied at `provenance/MSC_2020.csv`. Mathlib declarations are
Apache-2.0. The Reservoir manifest is taken from
`reservoir.lean-lang.org`; each row keeps that package’s own
`package_license`. The index repository is Apache-2.0.

## Honest limits

- Three Mathlib modules, not Mathlib. Syntax coverage is incomplete on
  the two short modules (2 of 11 and 3 of 5 declarations matched a source
  command; the geometry module matched 54 of 54).
- Universe parameters print as `u0`, `u1`, … and binders as `x0`, `x1`, …
  in first-appearance order. `Sort 0` prints `Prop` and `Sort 1` prints
  `Type`. Constant names are not renamed.
- Constant-pair fingerprints list unordered pairs only when the type uses
  at most 32 constants. Larger sets use the set fingerprint and
  `const_pair_truncated`.
- Keyword MSC tags on Reservoir packages are an explicit table. Bare
  “algebra” is not mapped. Disagreeing keywords leave the tag empty.
- JSON booleans and numbers are stored as `flag=` / `num=` text so a
  text query is not rejected by a boolean or date field.
