# Cyber advisory context and drafting

`xerj_common::cyber_advisory` resolves `CVE-YYYY-NNNN+` and `GHSA-xxxx-xxxx-xxxx` identifiers only from caller-supplied OSV, RustSec, or CVE corpus records. A malformed identifier or a record miss returns `AdvisoryError::UnknownAdvisoryId`; the module never invents affected ranges, fix commits, or locations.

Scores come from `xerj_common::cyber_score` ([`cyber-score.md`](./cyber-score.md)) and findings from `xerj_common::cyber_finding` ([`cyber-finding.md`](./cyber-finding.md)); this module defines no score or finding schema of its own.

## CVE/GHSA context

`CveContext::resolve` returns cited affected and patched versions, exact `file:line`/symbol locations, an optional full 40-hex fix commit, an optional CVSS vector, and cited similar historical bugs. Every evidence-bearing value references an `AdvisoryCitation`, which binds the corpus, record ID, fetch time, 40-hex pin, and byte-exact `PinnedCitation`. The shared finding schema validates each citation, including that `fetched_at` is `YYYY-MM-DD` or RFC 3339. The returned references use the stable `[corpus:record_id@pin_sha8]` form.

## Scores

`CyberAdvisory::draft(context, epss, kev)` takes no bare score, probability or flag:

- **CVSS** is `cyber_score::CvssEvaluation`, computed from the cited record's `cvss_vector` (CVSS 3.1 or 4.0). A record with no vector states that no score is available. The stored evaluation is recomputed from its vector on every verification, so a score that disagrees with its vector is refused even if the digest is rewritten.
- **EPSS** is `ThreatIntelField<EpssData>` and **KEV** is `ThreatIntelField<KevData>`. `Present` data must carry `source_corpus`, a 40-hex `pin_sha` and `fetched_at` (`YYYY-MM-DD` or RFC 3339), and its `cve_id` must be the advisory's CVE id or one of its CVE aliases. `Absent { reason }` states in the advisory and in the sealed JSON (`"status": "absent"`) that the data was not available; it is never defaulted to `0.0` or `false`.

The `## Score summary` section prints the computed score with its vector, each EPSS or KEV value with the corpus, pin and fetch date it came from, and each absence with its reason. EPSS and KEV lines cite the corpus they were read from as `[corpus:cve_id@pin_sha8]`.

## Advisory drafting

`CyberAdvisory::draft` renders summary, impact, affected versions, patches, workarounds and the score summary from a verified context. `verify_advisory_prose` fails closed unless every factual claim line uses a reference present in that context or in the supplied EPSS or KEV provenance. It also rejects uncited prose, unknown references, and banned filler such as `TODO`, `TBD`, `lorem ipsum`, or marketing placeholders. Structured values are repeated directly from evidence; no ranking model is allowed to fabricate patch ranges or hashes.

## Findings

Each cited affected-code span becomes one `CyberFinding` in `finding_report`:

- `scenario: advisory` and a `source_span` location (`file`, `line_start`, `line_end`, the symbol as `sink`).
- `cwe` is the record's. `cvss_vector` is the record's vector and `cvss_score` the score computed from it (the effective score: Environmental over Temporal over Base, as `cyber.score` reports it), which the shared schema recomputes with the same calculator; `severity` is its rating band. A record with no CVSS vector yields `severity: info` and a rationale that says severity is not assessed.
- `evidence` lists `CorpusEvidenceRef` values: the cited advisory record (`advisory`), the fix commit's record (`fix_commit`) and the similar past bugs' records (`pattern`).
- `status` is `candidate`: the finding restates what the corpus lists and verifies no target.

A record that cites no affected code yields no finding; a location is never invented. The findings are sealed by `CyberFindingReport::finalize` into `finding_report`.

## Sealing

`CyberAdvisory::to_jcs` validates prose, scores and findings and emits RFC 8785 canonical JSON whose `report_sha256` covers every other report field, including the sealed finding report. `verify_json` parses, validates, and verifies the digest. Callers still resolve and check the original `PinnedCitation` bytes at the immutable pin before treating corpus evidence as trusted.
