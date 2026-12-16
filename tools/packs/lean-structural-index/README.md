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
| Mathlib declarations with a kernel signature | 385823 |
| …modules that contained at least one | 8577 |
| …`uses_sorry` true | 0 |
| …`@[simp]` / `@[stacks]` / `@[wikidata]` after the source merge | 41828 / 511 / 157 |
| Reservoir repos cloned / clone-failed / skipped | 184 / 3 / 11 |
| Reservoir source-header declarations (no kernel signature) | 2981090 |
| Reservoir repos whose `lake exe cache get` returned in time | 0 |
| `xerj corpus build` | 393395 records in 51.166 s |
| `xerj corpus index` (`xerj-done`) | wall 66.8 s, 393395 records |

The MSC file and the MSC 2020 TeX from the same site contain the same
6603 codes (`tex_csv_equal` in `provenance/msc.json`). The prose on
msc2020.org says 529 three-digit and 6022 five-digit classes; those two
sentences do not match the CSV or the TeX, so the pack follows the files.

## What is indexed

Mathlib rows are compact signatures from every module under the imported
`Mathlib` environment at `ea064f7f72334cc02af2bd7c0e61b8bdb9826e10`
(Lean `v4.37.0-rc1`). The local-disk pass loaded 11221 modules in 3298 ms
and then wrote 378865 declarations from 8585 modules in 983374 ms.
Together with 165 modules already on disk, the JSONL is 8750 files,
385823 lines, 8158831588 bytes. That JSONL is not in git. `data/scale/`
is the compact form (head, typeclasses, signature key, constant-pair
fingerprint, attributes). Kind counts: theorem 292789, def 79333,
constructor 5073, recursor 4145, inductive 4139, opaque 344.

`EuclideanGeometry.dist_sq_eq_dist_sq_add_dist_sq_iff_angle_eq_pi_div_two`
has conclusion head `Iff` and typeclasses `NormedAddCommGroup`,
`InnerProductSpace`, `MetricSpace`, `NormedAddTorsor`.
`Sylow.exists_subgroup_card_pow_prime` has head `Exists` and typeclasses
`Group`, `Finite`, `Fact`. `CategoryTheory.yonedaLemma` has head
`CategoryTheory.Iso`, typeclass `CategoryTheory.Category`, and attribute
`stacks`. `Algebra.ZariskisMainProperty.of_finiteType` has head
`Algebra.ZariskisMainProperty`. Each of those four is the only hit of a
lookup on its head, typeclass list, and constant-pair fingerprint
(1.8–6.4 ms against the in-memory index). `collectAxioms` on all four
reported `Classical.choice`, `Quot.sound`, and `propext`. None of the
385823 Mathlib declarations had `uses_sorry` true.

Of the 198 math-related Reservoir packages, 9 are GPL, `mathlib` is the
olean extract above, and `PFR` was skipped by name. 187 were eligible.
184 cloned. Three clones 404'd (`Mintpath/p-neq-np-lean`,
`Project-Navi/ordvec-formalization`, `rainrzk/LeanPolyLog`). `lake exe
cache get` did not return within 6 seconds on any clone (20 seconds for
the first three). All 184 were therefore scanned as source headers only,
2981090 declarations, and none of those rows carries a kernel signature.
`FLT`, `PrimeNumberTheoremAnd`, and `carleson` are in the catalog but were
not math-related under the keyword rule, so they were not in the 198.

## Shard keys

`xerj code` keeps at most two hits per source file. `xerj corpus add`
writes one `records.jsonl` per recipe source, so the source slug is the
index-time shard:

- `msc-NN` — one two-digit MSC branch and every sub-branch under it
- `sc-NN` — compact Mathlib signatures for that MSC branch, at most 2000 records per file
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

Measured with `xerj v1.0.0-rc.105` after `xerj-done wall=66.8s records=393395`:

| Query | Client wall | Top hit |
|---|---|---|
| the full Pythagorean declaration name | 115 ms | that declaration (1 hit, server `took` 1 ms) |
| `CategoryTheory.yonedaLemma` | under 1 s | `CategoryTheory.yonedaLemma` (1 hit) |
| `Sylow` | 26 ms | MSC `20D20`, then `Sylow` |
| `51-XX Geometry` | 30 ms | `51-XX Geometry` |
| `leanprover-community mathlib` | 67 ms | `mathlib` |

The structural lookup (head + typeclass list + constant-pair fingerprint,
name not used as a key) returns exactly one hit for each of the four
declarations above. That index file is 185MB and is not committed; it is
rebuilt by `build_scale_pack.py`.

## Licences

MSC 2020 text is CC-BY-NC-SA-4.0 (Mathematical Reviews and zbMATH). The
CSV is copied at `provenance/MSC_2020.csv`. Mathlib declarations are
Apache-2.0. The Reservoir manifest is taken from
`reservoir.lean-lang.org`; each row keeps that package’s own
`package_license`. The index repository is Apache-2.0.

## Honest limits

- Reservoir rows are source headers. `lake exe cache get` timed out on
  every clone (6 s, or 20 s for the first three), so those 2981090 names
  have no elaborated type. Mathlib rows do. No repository mixed the two.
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
