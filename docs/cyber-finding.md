# Cyber finding schema (#2767, #2769)

`xerj_common::cyber_finding` is the shared, network-free finding schema and
evidence-gated report for the cyber pack scenarios. It is a typed library
primitive, not yet a registered recipe, MCP tool, or scanner; it sends no
traffic and resolves no names.

## Finding

One `CyberFinding` flows between scenarios (review, exploitability, score,
advisory):

| Field | Meaning |
| --- | --- |
| `id` | Unique within a report; 1-128 of `[A-Za-z0-9._:-]` |
| `scenario` | `code_review`, `blackbox`, `fuzz_plan`, `exploitability`, `score`, `advisory` |
| `title`, `rationale` | Nonblank text without control characters (rationale may span lines) |
| `cwe` | Optional `CWE-<digits>` (positive, no leading zero, up to six digits) |
| `location` | `source_span` (#2771) or `endpoint` (#2772) |
| `severity` | `info`, `low`, `medium`, `high`, `critical` |
| `cvss_vector`, `cvss_score` | Optional. A `cvss_vector` must be a valid `CVSS:3.1` or `CVSS:4.0` vector, and both `severity` and `cvss_score` (if set) must equal the effective score `cyber_score` (#2775) computes for it (`0.0` info, `<4.0` low, `<7.0` medium, `<9.0` high, else critical). With no vector, a score must be finite in `0.0..=10.0` and agree with `severity` |
| `evidence` | Corpus references (below) |
| `status` | `confirmed`, `candidate`, `not_reachable`, `abstained` |
| `confidence` | Optional calibrated `hub_evidence::Confidence` |
| `abstain` | Must be true exactly when `status` is `abstained` |

Locations:

- `source_span { file, line_start, line_end, sink?, taint_source? }`: a plain
  relative path (no `..`, leading `/`, backslash, `:` or control characters)
  and a 1-based line range with `line_start <= line_end`.
- `endpoint { target, method?, path }`: a bare host or IP (no scheme, port,
  userinfo, slash or whitespace), an uppercase HTTP method, and an absolute
  path without `..` segments (raw or `%2e%2e`), fragments or control characters.

### Evidence

`CorpusEvidenceRef { corpus, record_id, kind, pin_sha, fetched_at,
pinned_citation? }` cites a corpus record. `kind` is `advisory`, `fix_commit`,
`poc` or `pattern`; `pin_sha` is the full lowercase 40-hex commit the corpus was
pinned at; `fetched_at` is `YYYY-MM-DD` or RFC 3339. When present, a
`PinnedCitation` (see `hub_evidence`) must be valid and carry the same corpus
and commit. Duplicate references are refused.

### CVSS

The vector is the evidence for the rating, so it is recomputed rather than
trusted: `severity` and `cvss_score` are checked against the score the shared
calculator `cyber_score::CvssEvaluation::parse(vector)?.effective_score()`
gives, so a Critical vector cannot be sealed as Info. That is the same score a
`cyber_score::CyberScoreReport` reports for the vector: for `CVSS:3.1` the
Environmental score if any Environmental metric is set, else the Temporal
score if any Temporal metric is set, else the Base score; for `CVSS:4.0` the
CVSS-B, -BT, -BE or -BTE score. A vector the calculator rejects (incomplete,
duplicate or unknown metrics, a `CVSS:4.0` vector out of canonical order,
`CVSS:3.0`) is refused.

## No finding without evidence

`CyberFinding::validate` fails closed: any finding that is not an abstention
must cite at least one valid evidence reference. `CyberFindingReport::finalize`
does not guess; it converts such a finding into an explicit abstention
(`abstain = true`, `status = abstained`, rationale annotated) before sealing.
Malformed locations, CWEs, evidence, scores or CVSS vectors are errors, not abstentions.

## Scope

`blackbox` and `exploitability` findings, and any finding with an `endpoint`
location, require a declared `cyber_scope::ScopeGuard`:

```rust
let report = CyberFindingReport::verify_with_scope(
    session_id, findings, &guard, InputOrigin::AuthorizedControlPlane, now,
)?;
```

`finalize` refuses these findings with `ScopeRequired`. With a guard, the
authorization window and trusted origin are checked for the whole report, each
endpoint target must be authorized (out-of-scope refuses the whole report, even
for an abstained finding), `blackbox` findings must be endpoints, and the work
order is echoed in `scope`. `recheck_scope` re-authorizes a deserialized report
against the caller's own guard and refuses a mismatched echo.

`verify_json` does not check scope. The echoed `scope` in a report is only
what the report claims, and the receipt is an unkeyed hash, so anyone can
produce a well-formed report with any `scope`. Before trusting the scope or
any endpoint finding of a report you did not build yourself, call
`recheck_scope` with your own `ScopeGuard`. Authorization
remains the caller's control-plane decision; repository text cannot grant it.

## Receipt

`report_sha256` is the SHA-256 of the RFC 8785 (JCS) canonical form of
`{report_version, session_id, findings, scope}`; the digest is not part of its
own pre-image. `to_jcs` and `verify_json` re-check every invariant and the
digest, reject unknown or duplicate members, and cap size at 8 MiB. The digest
proves the report was not altered, not that its claims are true or who produced
them.
