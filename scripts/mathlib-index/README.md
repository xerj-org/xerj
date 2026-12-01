# Mathlib declaration catalog

One JSON record per user-facing declaration in Mathlib, read from the
precompiled `.olean` files. Nothing in this directory recompiles Mathlib.

Pin, checked by `extract.sh` before it writes:

* mathlib `02a839bc624a28155c9f37ede1e7945c955633f4`
* Lean `v4.37.0-rc1` (`leanprover/lean4:v4.37.0-rc1`)

```sh
bash scripts/mathlib-index/extract.sh
python3 scripts/mathlib-index/align_literature.py \
  --records scripts/mathlib-index/out/records \
  --modules scripts/mathlib-index/out/module_docs.jsonl \
  --cross-refs scripts/mathlib-index/out/cross_refs.jsonl \
  --curated scripts/mathlib-index/curated_tags.json \
  --msc scripts/mathlib-index/msc2020_topics.json \
  --out scripts/mathlib-index/out/alignments.jsonl \
  --summary scripts/mathlib-index/out/alignment-summary.json
python3 scripts/mathlib-index/test_mathlib_index.py
```

`extract.sh` refuses a checkout whose `HEAD` is not the pin, and it refuses
a `lean --version` that is not `v4.37.0-rc1`, before deleting `out/`.
`MATHLIB_SRC` overrides the checkout. The default is
`/tmp/mathlib-index/mathlib4`. The first run of an empty checkout fetches
that commit and runs `lake exe cache get`.

The Lean walker keeps a declaration when its defining module is under
`Mathlib`, the name is not internal, and the kernel kind is an axiom,
theorem, definition, abbreviation, inductive, structure, or class.
`lemma` is a theorem at the kernel. Constructors and recursors are not
listed. `used_constants` is the direct `getUsedConstantsAsSet`, filtered
the same way and capped at 64. `axioms` is `collectAxioms`, which on these
oleans is the set stored when the olean was built.

Alignments never share a confidence across evidence types. A URL on a
`docstring_citation` is a substring of the docstring it was read from. A
URL on a Mathlib cross-reference attribute is `Database.url` from
`Mathlib/Tactic/CrossRefAttribute.lean` applied to the id the environment
returned. `name_match_candidate` rows have no URL. MSC topics in
`msc2020_topics.json` are a matching dictionary of codes and short titles,
not a copy of the MSC.

The generated JSONL under `out/` is gitignored. The pack recipe is
`tools/packs/mathlib-declarations/recipe.toml`.
