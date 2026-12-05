# Cyber code review

`xerj_common::cyber_code_review` is a deterministic, local source-review primitive. It does not execute the reviewed code, fetch repositories, make network calls, or authorize network access.

It is built on the shared finding schema in `xerj_common::cyber_finding` ([`cyber-finding.md`](./cyber-finding.md)); it defines no finding, evidence or seal type of its own.

## Findings and evidence

`CodeReviewReport::evaluate` combines `TaintCandidate` values with built-in rules for Rust, Python, TypeScript/JavaScript, Go, and SQL. Recipes can supply additional `SourceSinkRule` values. A candidate is ranked only when a source and sink match, no sanitizer or guard for the matched rule is present, and at least one `PriorVulnRecord` has the same CWE and some token overlap with the candidate.

Each ranked candidate is a `CyberFinding`:

- `scenario: code_review` and a `source_span` location: `file`, one-based inclusive `line_start` and `line_end`, the sink, and the known source path as `taint_source`.
- `cwe` and `severity` come from the matched rule. `severity` is the impact band of the weakness class the rule looks for (command and SQL injection and code injection `high`, path traversal and DOM XSS `medium`); it is a triage hint, and no CVSS vector or score is set. `status` is `candidate`: a match is something to review, never a confirmed vulnerability.
- `evidence` is the best matching prior vulnerabilities as `CorpusEvidenceRef` values (`corpus`, `record_id`, `kind`, 40-hex `pin_sha`, `fetched_at` as `YYYY-MM-DD` or RFC 3339, `pinned_citation`), at most 16 per finding. The shared schema validates them; this module additionally requires a byte-exact `PinnedCitation` on every prior vulnerability.

A candidate with no matching rule, a sanitizer or guard, or no corpus evidence becomes an abstained `CyberFinding` (`status: abstained`, no evidence) and is never reported as a finding.

## Sealing and detail

The findings are sealed by `CyberFindingReport::finalize` into the report's `finding_report`, which carries the only RFC 8785 `report_sha256`. This module adds, by `finding_id`:

- `ranking`: the lexical similarity of each ranked finding. Exact CWE plus the matched rule is the structural signal and token Dice similarity the tie breaker; it is not a calibrated probability.
- `abstentions`: the `AbstentionReason` (`no_matching_rule`, `sanitized`, `no_corpus_evidence`) of each abstained finding.

`verify` re-checks the shared report, then that the ranking is ordered, in range and bound to the sealed findings, and that every abstention names an abstained finding. `to_jcs` emits RFC 8785 canonical JSON after `verify`; `verify_json` parses and verifies, so tampering fails closed.

Callers remain responsible for obtaining the original corpus bytes at each immutable pin and verifying `PinnedCitation` spans with `PinnedCitation::verify_bytes`. This module deliberately never treats a mutable HEAD checkout as provenance.

## `evaluate_seeded_benchmark` is a unit fixture, not a benchmark

`evaluate_seeded_benchmark` accepts caller-supplied candidate fixtures and the indices of known vulnerable cases, then computes precision, recall, and F1 of `CodeReviewReport::evaluate` against them. The module's own test runs it on four hand-built cases: vulnerable command and SQL examples, a sanitized command, and an unevidenced path traversal. Precision, recall and F1 of 1.0 there only show that the ranking and abstention plumbing works on four cases the rules were written alongside. They are not a benchmark result, say nothing about precision or recall on real code, and must not be quoted as one. A real evaluation needs held-out, independently labelled code.
