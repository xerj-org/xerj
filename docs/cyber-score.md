# Cyber scoring (`cyber.score`, #2775, #2767, #2769)

`xerj_common::cyber_score` implements deterministic CVSS v3.1 and CVSS v4.0
scoring in Rust, attaches EPSS and CISA KEV context from hub corpora with
mandatory provenance and fetch dates, and derives business-impact priority
notes from user-supplied asset context.

## Deterministic CVSS v3.1 and v4.0

- **CVSS v3.1 (`score_cvss_v31`)**: parses and validates Base (`AV`, `AC`, `PR`,
  `UI`, `S`, `C`, `I`, `A`), Temporal (`E`, `RL`, `RC`), and Environmental
  (`CR`, `IR`, `AR`, `MAV`, `MAC`, `MPR`, `MUI`, `MS`, `MC`, `MI`, `MA`)
  metrics using integer-exact Appendix A `RoundUp` and the v3.1 Modified Impact
  exponent (`13`).
- **CVSS v4.0 (`score_cvss_v40`)**: validates canonical metric ordering across
  Base, Threat (`E`), Environmental, and Supplemental (`S`, `AU`, `R`, `V`,
  `RE`, `U`) metrics, derives the `EQ1..EQ6` MacroVector and nomenclature
  (`CVSS-B`, `CVSS-BT`, `CVSS-BE`, `CVSS-BTE`), and interpolates severity
  distances against the official FIRST lookup table. A unit test pins all 270
  MacroVector values to FIRST's `cvss_lookup.js` so the table cannot drift.
- **Invalid vectors**: missing mandatory metrics, duplicate keys, unknown metric
  values, or out-of-order CVSS v4.0 metrics return `ScoreError::InvalidCvssVector`.

## EPSS and CISA KEV provenance

Both `epss` and `kev` are typed as `ThreatIntelField<T>`:

- `Present(T)` requires a valid `CVE-YYYY-NNNN+` identifier, `source_corpus`, a
  40-hex lowercase `pin_sha`, and a `fetched_at` date (`YYYY-MM-DD` or RFC 3339),
  plus optional `PinnedCitation` verification.
- `Absent { reason }` states explicitly why data is unavailable (`"status": "absent"`).
  Absent values are never guessed or defaulted to `0.0` or `false`.

## Business impact and scope guard

`CyberScoreReport::evaluate` combines CVSS, EPSS/KEV, and optional
`AssetContext` (`criticality`, `data_classification`, `exposure`,
`compensating_controls`, `endpoint_target`) into a deterministic
`BusinessImpact` (`PriorityTier::P1..P4` and provenance notes) sealed with an
RFC 8785 (JCS) `report_sha256` (an unkeyed integrity digest, see below).
When `endpoint_target` is set, evaluation
requires `CyberScoreReport::evaluate_with_scope` with an active
`cyber_scope::ScopeGuard`.

## Verifying a report

`CyberScoreReport::verify_json` (and `verify`) re-run the same input checks as
`evaluate` (finding id, CVE ids, EPSS/KEV ranges and provenance, asset
context), recompute the CVSS scores and business impact, and recompute the
digest. Malformed input is an error, never a panic.

`report_sha256` is an unkeyed SHA-256 of the JCS form: it detects accidental
change, not forgery, because anyone can re-seal an edited report. For the same
reason `verify_json` does not authorize anything: the echoed `scope` is
whatever the report claims. Before treating a report with an `endpoint_target`
as authorized, call `CyberScoreReport::recheck_scope` with your own
`ScopeGuard`; it requires the echoed `WorkOrder` to equal the guard's scope,
a trusted origin, a time inside the window, and an in-scope target.
