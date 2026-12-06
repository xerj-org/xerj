# math-literature-bridge

Human mathematics catalogs joined to Mathlib `02a839bc624a28155c9f37ede1e7945c955633f4` by exact identifier. A record is `formalized` only when a Mathlib source attribute or an official list names that identifier. Title similarity is not a link.

Regenerate with the checkouts this machine used:

```sh
python3 scripts/literature-bridge/ingest.py \
  --stacks /path/to/stacks-project \
  --mathlib /path/to/mathlib4
```

Mathlib must be commit `02a839bc624a28155c9f37ede1e7945c955633f4`. The Stacks checkout recorded here is `a04446e57ec1fbc252a871afcec7752fb2807b14`.

## What was ingested

| Catalog | Records | Formalized | Missing | Evidence |
|---|---:|---:|---:|---|
| Stacks Project tags (theorem, lemma, proposition, definition) | 14853 | 382 | 14471 | `@[stacks TAG]` |
| Wikidata theorems and conjectures, plus the 1000-plus Q-IDs | 3473 | 221 | 3252 | `@[wikidata Q]` or `docs/1000.yaml` |
| Mathlib 100 theorems (`docs/100.yaml`) | 100 | 78 | 22 | `decl` / `decls` in that file |

Stacks tags joined to a TeX environment: 14852. Tags with no environment text located: 1. Those still ship, with an empty excerpt.

Wikidata SPARQL returned 3315 items (`wdt:P31` theorem Q65943 or conjecture Q319141). MSC 2020 is Wikidata property P3285 when the item has one. 9 records have an MSC code.

Shard files: 161 under `shards/`. The largest shard holds 422 records. `xerj code` keeps two hits per source file, so each section bucket is also split by status (`-f` formalized, `-m` missing) instead of one `records.jsonl`.

## Licences

- Stacks Project statement excerpts are **GFDL-1.2**, capped at 480 characters, with the tag URL on every record. The licence text is `STACKS-GFDL-1.2.txt`. They are not Apache-2.0.
- Wikidata labels and descriptions are **CC0-1.0**.
- `docs/100.yaml` and `docs/1000.yaml` are Mathlib, **Apache-2.0**.

## Not ingested

ProofWiki: one request to the MediaWiki API returned HTTP 403 (Forbidden). No pages were fetched and no ProofWiki text is in the pack. Encyclopedia of Mathematics: one request to its API returned HTTP 502 (Bad Gateway). No EoM pages were fetched. Where a Wikidata item already carries ProofWiki ID (P6781) or Encyclopedia of Mathematics article ID (P7554), that identifier is stored from Wikidata. Mathlib @[stacks] tags absent from this Stacks tag list: 21. Mathlib @[wikidata] Q-IDs that are not a theorem, a conjecture, or a 1000-plus entry: 156. Those identifiers are listed in provenance and are not turned into catalog rows.

## Build

```sh
xerj corpus build math-literature-bridge --recipe tools/packs/math-literature-bridge/recipe.toml
xerj corpus add math-literature-bridge --from "$XERJ_CODE_HOME/builds/math-literature-bridge/pack/math-literature-bridge"
xerj corpus index math-literature-bridge
xerj code math-literature-bridge "Yoneda lemma" -k 40 --json
```

This pack is not published to `hub.xerj.org` and is not linked from `xerj.org`.
