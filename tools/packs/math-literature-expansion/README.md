# math-literature-expansion

Open mathematics literature for Xerj Math: ProofWiki statements from the
Kiwix ZIM, OpenAlex and arXiv bibliographic metadata, and a separate
historical dating file. Sharded by MSC branch so `xerj code` does not
collapse the corpus under its two-hits-per-file cap.

Counts are written by `scripts/math-literature-expansion/build.py` from
the run that produced `pack-stats.json`.

<!-- COUNTS:BEGIN -->
| Source | Records | What was stored | Licence |
|---|---:|---|---|
| proofwiki | 3589 | title, kind, lead statement (capped), URL | CC-BY-SA-3.0 |
| openalex | 8170 | title, year, DOI, arXiv id, topic, concepts, cited_by_count | CC0-1.0 |
| arxiv | 33133 | title, announced date, categories, DOI, arXiv id | arxiv-metadata-reuse-permitted |
| theorem-date | 481 | named theorem with at least one sourced date | CC0-1.0 and CC-BY-SA where a snippet is quoted |

Corpus records: **45373**.
MSC branches occupied: **17** (including unclassified).
Index files (recipe sources): **830**.
Theorem-date rows: **481** (examined 7261).
Last assembly seconds: **29.148** (OpenAlex, arXiv, Wikidata, PlanetMath sentences, and Wikipedia extracts were read from the cache of the fetches below).
<!-- COUNTS:END -->

## Measured timings

Cold fetches, from the logs of the runs that performed them:

| Stage | Seconds | Log |
|---|---:|---|
| Probes (ProofWiki, EoM, Kiwix listing, Internet Archive, arXiv policy, OpenAlex root) | 10.445 | `/tmp/mathlit-build.log` |
| OpenAlex top-cited pages | 21.152 | same |
| ProofWiki ZIM read | 6.035 | same |
| Wikidata id query | 0.871 | same |
| Wikidata entity claims | 36.54 | same |
| Wikipedia category and list walk | 5.327 | same |
| PlanetMath page probe (2500 URLs) | 324.788 | same |
| arXiv title harvest, joined | 479.668 | same |
| That run's wall clock | 967.344 | same |
| Wikipedia lead extracts used by the committed dates (rights text matched CC BY-SA 4.0) | 41.65 | `/tmp/mathlit-dates.log` |

`xerj` release binary `cargo +1.97.1 build --release -j 3 -p xerj-server` finished in 17 m 36 s, exit 0. Then, lexical mode:

| Command | Result |
|---|---|
| `xerj corpus build math-literature-expansion --recipe tools/packs/math-literature-expansion/recipe.toml` | 9.731 s. 45373 envelopes → 43721 records, 16 hash-shard files |
| `xerj corpus add math-literature-expansion --from <pack>` | 0.407 s. 43721 records, 830 sources |
| `xerj corpus index math-literature-expansion` | wall 8.4 s, exit 0, 830 jsonl files, 43721 records |

`xerj code` (hits / distinct files). Ten hits from ten files is the two-hits-per-file cap having a separate file per shard to draw from:

| Query | k | hits | distinct files | seconds |
|---|---:|---:|---:|---:|
| Fermat little theorem | 10 | 10 | 10 | 0.092 |
| Pythagorean theorem | 5 | 5 | 5 | 0.042 |
| Yoneda lemma | 10 | 10 | 10 | 0.034 |
| Weierstrass factorization | 5 | 5 | 5 | 0.027 |

A recipe whose `msc-05-p00` path was `generated/not-a-branch/msc-05-p00` exited 1 with `source root ... cannot be read` and left generation 1 (43721 records, manifest mtime unchanged). `xerj corpus build ghost --recipe /tmp/does-not-exist.toml` exited 1. Running that and then `xerj corpus add` of the missing pack exited 2 and created no corpus directory.

## Licences

ProofWiki excerpts are the lead statement only, from the Kiwix ZIM
whose article footer links to CC BY-SA 3.0, and the live
`ProofWiki:Copyrights` page was fetched on this run. Proofs are not
stored. The Encyclopedia of Mathematics is not in the pack: the live
site's status, the missing ZIM, and the Internet Archive item's
`unknowncopyright` subject are in `provenance.json`. Original EoM
articles remain Springer copyright; that text was not copied.

OpenAlex rows are metadata (title, year, DOI, arXiv id, topics,
concepts, citation count). Abstracts are not stored. arXiv rows are
bibliographic metadata under the OAI metadata policy at
https://info.arxiv.org/help/oa/metadataPolicy.html. Abstracts are not stored.

MSC branch labels in `msc-branches.json` are the PlanetMath fem2016
repository names (CC BY-SA 3.0). The MSC2020 schedule file at
msc2020.org is CC BY-NC-SA 4.0 and was not copied. A record's `msc`
is a Wikidata P3285 prefix when that property is present and
unambiguous, otherwise a mechanical match of an arXiv category name
or topic name against those labels, otherwise `unclassified`.

`theorem-dates.json` lists a year only when Wikidata states it
(P575, P571, P577, P585, with the returned precision) or when a
Wikipedia or PlanetMath intro sentence uses an explicit cue such as
"proved in 1995". Birth years, bare citations, and centuries are
not converted into years.

## Build, index, query

```sh
python3 scripts/math-literature-expansion/build.py --cache /tmp/mathlit-cache
xerj corpus build math-literature-expansion --recipe tools/packs/math-literature-expansion/recipe.toml
xerj corpus add math-literature-expansion --from ~/.xerj-code/builds/math-literature-expansion/pack/math-literature-expansion
xerj corpus index math-literature-expansion
xerj code math-literature-expansion "Fermat little theorem" -k 10
```

Tests, with no network:

```sh
python3 -m unittest discover -s scripts/math-literature-expansion/tests -q
```
