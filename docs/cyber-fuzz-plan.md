# Cyber fuzz plan (`cyber.fuzz_plan`, #2773, #2767, #2769)

`xerj_common::cyber_fuzz_plan` is a network-free planning primitive. It does
not fetch corpora, compile harnesses, run a fuzzer, or send traffic. Ranking
uses caller-supplied surface signals and cited corpus bugs. There is no model.

It is built on the shared finding schema in `xerj_common::cyber_finding`
([`cyber-finding.md`](./cyber-finding.md)); it defines no finding, evidence,
severity or seal type of its own. Ranked targets and matched crash buckets are
`CyberFinding` values with `scenario: fuzz_plan`, citing `CorpusEvidenceRef`
values (`corpus`, `record_id`, `kind`, 40-hex `pin_sha`, `fetched_at`,
`pinned_citation`), and rated with `FindingSeverity`. They are sealed by
`CyberFindingReport::finalize`, which carries the one RFC 8785 (JCS)
`report_sha256`. This module keeps the ranking, the seed and dictionary
selection, the crash dedup and the harness text.

## Entry-point ranking

`rank_candidates` scores each `FuzzCandidate` with an integer formula:

- untrusted bytes, slice, or reader input: 40
- unsafe blocks: 10 each, capped at 3
- arithmetic or length parsing: 20
- recursion: 15
- similarity to cited bugs: shared identifier tokens (5 each, capped at 3)
  plus 10 when the entry kind keyword appears in the bug summary, then capped
  at 40 across all citations

Ties break by function, file, line, then candidate id. A cited bug is a
`CitedBug`: a `CorpusEvidenceRef` plus the `cwe` and `summary` the ranking and
crash matching read.

Each ranked target is a `CyberFinding` with id `target:<candidate id>`, a
`source_span` location (the candidate's file, line and function as `sink`),
`status: candidate`, `severity: info` (a ranked target is a plan item, not a
defect), the cited bugs as `evidence`, and a rationale that names the score
inputs. `TargetRanking` records the rank, score and entry kind by finding id.

A candidate with no cited bug is an abstained finding (`status: abstained`, no
evidence) with an explicit exclusion reason, indexed by `AbstainedCandidate`.
It is not given a guessed citation.

## Seeds, dictionaries, and the licence gate

`select_seeds` and `select_dictionary` use `hub::LicenceClass`. An `Excluded`
corpus returns `FuzzPlanError::ExcludedCorpusLicence` and contributes nothing.

Provenance (`corpus`, `record_id`, `pin_sha`, `fetched_at`) is recorded for
every selected seed and token. Corpus bytes are not:

- A seed is a name, provenance and a `content_sha256`; its bytes never enter
  the module.
- A dictionary token is read as a `DictionaryToken` and reported as a
  `DictionaryEntry`: its `token_sha256` and provenance always, its text only
  for `AdaptWithAttribution`. An `ApproachOnly` token ("read, do not copy")
  contributes its hash and provenance only, never its text, to the report or
  to the harness skeletons. `verify` refuses a report that reproduces the
  text of an `ApproachOnly` token.

A unit test seeds an `ApproachOnly` token and seed and checks that the token's
bytes appear in neither the report JSON nor any skeleton, while its hash and
provenance do.

## Crash triage

`dedup_crashes` normalizes stack frames before hashing:

- ASLR `0x` addresses and `+0x` offsets are removed
- `(BuildId: …)` and bare `BuildId:` hex are removed
- `file:line:column` keeps `file:line`
- crate, module, function, and `file:line` are preserved

The bucket key is SHA-256 of the sanitizer kind, the normalized signal, and
the top 8 frames. Input order does not change the buckets. A known `CitedBug`
matches only when its `record_id` or a backticked / snake_case symbol from its
summary appears in a normalized frame. Unmatched crashes stay unmatched.

A bucket's `severity` is a `FindingSeverity` from the sanitizer and signal, and
is raised to `critical` only for a matched memory-corruption CWE. A bucket that
matches a cited bug and whose top frames name a supplied candidate's function
is also a `CyberFinding` (id `crash:<hash>`, `status: candidate`, the candidate's
location, the bug records as `evidence`, the bucket's `severity`); the bucket
records its `finding_id`. A finding has one severity, so the bucket and the
finding cannot disagree, and `verify` checks that they do not.

## Harness skeletons

`generate_harnesses` emits text for each ranked target finding:

- cargo-fuzz: `libfuzzer_sys::fuzz_target!`
- libFuzzer: `LLVMFuzzerTestOneInput`
- AFL++: `afl::fuzz!`

Only the target's function, file and line reach the text. The skeletons are not
compiled or executed here.

## Sealed report

`FuzzPlanReport::plan` seals `report_version` `xerj-cyber-fuzz-plan/v1`. The
shared `finding_report` holds the ranked targets, abstentions and matched crash
buckets; `ranking`, `abstained`, `seeds`, `dictionary`, `crash_buckets` and
`harnesses` hold the rest. The detail has no digest of its own: `verify`
re-checks the shared report, then that the ranking, abstentions and crash
buckets name sealed findings, that every finding is accounted for, and that the
dictionary reproduces no text its licence forbids. `to_jcs` emits canonical
JSON. `verify_json` rejects duplicate object keys.

Focused check, from `engine`:

```text
cargo test -p xerj-common --lib cyber_fuzz_plan
```
