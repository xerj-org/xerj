# math-reference-canon

Open-licence mathematics reference entries — theorems, lemmas, propositions,
corollaries, conjectures, and definitions — deduplicated across encyclopedias
and sharded by MSC 2020 branch so `xerj code` does not collapse the corpus
under its two-hits-per-file cap.

The numbers in the counts table are written by `scripts/math-canon/build.py`
from the run that produced `canon-manifest.json`. They are not estimates.

<!-- COUNTS:BEGIN -->
| Source | Raw entries | Theorem-like | Access |
|---|---:|---:|---|
| nlab | 20820 | 595 | ok |
| kerodon | 7239 | 3245 | ok |
| planetmath | 9477 | 6639 | ok |
| wikipedia | 2875 | 2613 | ok |
| proofwiki | 0 | 0 | blocked (404,200,404,403,403) |
| eom | 0 | 0 | blocked (502,502,502,502,502) |

Deduplicated canonical records: **12073**.
Canonical records with two or more sources: **537**.
Pairwise overlap (canonical records that carry both sources): nlab|planetmath=120, nlab|wikipedia=232, planetmath|wikipedia=387.

MSC branch sizes (canonical records):

| Branch | Records |
|---|---:|
| 00 | 76 |
| 01 | 89 |
| 03 | 502 |
| 05 | 193 |
| 06 | 156 |
| 08 | 50 |
| 11 | 758 |
| 12 | 150 |
| 13 | 216 |
| 14 | 132 |
| 15 | 299 |
| 16 | 217 |
| 17 | 68 |
| 18 | 3462 |
| 19 | 4 |
| 20 | 361 |
| 22 | 44 |
| 26 | 271 |
| 28 | 123 |
| 30 | 166 |
| 31 | 13 |
| 32 | 77 |
| 33 | 36 |
| 34 | 61 |
| 35 | 21 |
| 37 | 55 |
| 39 | 10 |
| 40 | 165 |
| 41 | 16 |
| 42 | 25 |
| 43 | 8 |
| 44 | 17 |
| 45 | 2 |
| 46 | 185 |
| 47 | 51 |
| 49 | 9 |
| 51 | 336 |
| 52 | 29 |
| 53 | 132 |
| 54 | 359 |
| 55 | 119 |
| 57 | 50 |
| 58 | 20 |
| 60 | 169 |
| 62 | 76 |
| 65 | 31 |
| 68 | 150 |
| 70 | 1 |
| 78 | 1 |
| 81 | 17 |
| 82 | 1 |
| 83 | 2 |
| 86 | 1 |
| 90 | 3 |
| 91 | 23 |
| 92 | 4 |
| 93 | 10 |
| 94 | 26 |
| 97 | 12 |
| unclassified | 2413 |

<!-- COUNTS:END -->

## What is in a record

Each canonical record is one mathematical entry. `origin_sources` lists every
encyclopedia that contributed. `record_licence` is the licence of what was
actually stored. `msc_method` says how the branch was chosen:

| method | meaning |
|---|---|
| `source` | an MSC code printed on the PlanetMath article |
| `source-repo` | no code on the article; the PlanetMath repository is that MSC branch |
| `wikidata` | Wikidata property P3285 on the Wikipedia page's QID |
| `work-domain` | Kerodon, which has no per-tag MSC; filed under 18-XX |
| `keyword:<rule>` | a tested rule in `scripts/math-canon/mathcanon/msc.py`, used only when no code was present |
| `unclassified` | no code and no keyword rule |

## Sources and licences

| Source | What is stored | Licence |
|---|---|---|
| PlanetMath `planetmath/*` MSC repositories (the fem2016 collection) | title, type, synonyms, MSC codes, and the first theorem-like environment | CC-BY-SA-3.0, from each repository's `LICENSE` |
| Wikipedia `List of theorems`, `List of lemmas`, `List of conjectures`, and the `Category:Mathematical theorems` tree | title, kind, Wikidata QID, P3285 when present, intro extract | CC-BY-SA-4.0, with the article URL and a contributors line on the excerpt |
| nLab `all_pages` | title, URL, kind taken from the title, and at most one subject cross-link | no formal licence (the nLab home page says so). Page prose is not stored |
| Kerodon tag pages | tag, environment kind, identifier, section heading, URL | no open licence is stated on kerodon.net/about. The statement after the identifier is not stored |
| ProofWiki | nothing, unless an official API or dump responds | the manifest records the HTTP status of each attempt |
| Encyclopedia of Mathematics | nothing, unless an official API or dump responds | Springer book text is not fetched. The manifest records the HTTP status |

Wolfram MathWorld is not requested.

The MSC 2020 **branch catalog** (`msc2020-branches.json`) is the 63 top-level
`-XX` rows of <https://msc2020.org/MSC_2020.csv>. Mathematical Reviews and
zbMATH publish that classification under **CC BY-NC-SA 4.0**. The file is not
covered by the Apache-2.0 licence of the surrounding code. The rest of the
MSC schedule is not vendored.

## Why the shards are MSC branches

`xerj code` keeps at most two hits per source file (`MAX_PER_FILE` in
`engine/crates/xerj-common/src/xccode/mod.rs`). `xerj corpus add` writes one
`records.jsonl` per recipe source and concatenates the pack's hash shards, so
hash sharding does not change that cap. This recipe declares one `dir` source
per non-empty MSC branch. A branch with more than 100 records is spread
across `msc-NN-pXX` sources by a stable hash of the record id, because slicing
a branch in id order would leave a query's hits in one file. After
`corpus add`, each of those sources is its own file and a top-k page can draw
two hits from each file.

## Build, index, query

```sh
python3 scripts/math-canon/build.py --cache /tmp/math-canon-cache
xerj corpus build math-reference-canon --recipe tools/packs/math-reference-canon/recipe.toml
xerj corpus add math-reference-canon --from ~/.xerj-code/builds/math-reference-canon/pack/math-reference-canon
xerj corpus index math-reference-canon
xerj code math-reference-canon "Fermat little theorem" -k 10
```

`build.py` expects PlanetMath MSC repositories as shallow clones under
`--cache/planetmath/<repo>`. It does not commit those clones. Generated shard
JSONL is `tools/packs/math-reference-canon/generated/` and is gitignored when
it is large; `canon-manifest.json`, `pack-stats.json`, `recipe.toml`,
`msc2020-branches.json`, and `samples/records.jsonl` stay in the repository.

Tests, with no network:

```sh
python3 -m unittest discover -s scripts/math-canon/tests -v
```

## What was run

`canon-manifest.json` `seconds` is the last `build.py` invocation, which read a
warm HTTP cache and the PlanetMath checkout already on disk: **5.331 s**.
The cold Kerodon fetch that filled that cache printed `seconds=497.214` for
8000 tag pages; a second invocation then fetched the remaining 189 linked tags
and finished with `pages=8189`, `complete=true`, and zero missing tags.

Against a release binary of this tree (`cargo build --release -j 4 -p xerj-server`,
Rust 1.97.1, 17 m 24 s compile):

| Command | Result |
|---|---|
| `xerj corpus build math-reference-canon --recipe tools/packs/math-reference-canon/recipe.toml` | 1.103 s. 12073 envelopes → 12073 records, 32 hash-shard files |
| `xerj corpus add math-reference-canon --from <pack>` | 0.102 s. 12073 records, 159 source directories |
| `xerj corpus index math-reference-canon` | wall 3.6 s, exit 0, 159 jsonl files, 12073 records |

`xerj code` on that index (lexical embedder, the default). Each line is hits and distinct source files, which is the two-hits-per-file cap having more than one file to draw from:

| Query | k | hits | distinct files | time |
|---|---:|---:|---:|---:|
| Fermat little theorem | 10 | 10 | 9 | 0.038 s |
| Yoneda lemma | 10 | 10 | 9 | 0.029 s |
| Pythagorean theorem | 5 | 5 | 4 | 0.031 s |
| lemma | 10 | 10 | 8 | 0.027 s |

The top Fermat hit was "Fermat's little theorem". Two Yoneda hits shared one file and the other eight came from other files.
