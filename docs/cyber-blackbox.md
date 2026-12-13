# Cyber black-box planning (`cyber.blackbox`, #2772, #2767, #2769)

`xerj_common::cyber_blackbox` implements attack-surface mapping and
corpus-backed test-case planning against targets the operator explicitly
authorizes. It is a pure-Rust planning primitive: `xerj` plans and sends no
network traffic itself and resolves no DNS names.

It is built on the shared finding schema in `xerj_common::cyber_finding`
([`cyber-finding.md`](./cyber-finding.md)); it defines no finding, evidence or
seal type of its own.

## Findings and sealing

`CyberBlackboxReport::plan` emits one `CyberFinding` per planned test case and
one abstained `CyberFinding` per endpoint that matches no corpus pattern:

- `scenario: blackbox` and an `endpoint` location (`target`, `method`, `path`);
  the optional parameter is named in `title`, `rationale` and the black-box
  detail below.
- `evidence` is the pattern's `CorpusEvidenceRef` (`corpus`, `record_id`,
  `kind: pattern`, 40-hex `pin_sha`, `fetched_at` as `YYYY-MM-DD` or RFC 3339,
  optional `PinnedCitation`), validated by the shared schema.
- `cwe` is the pattern's `CWE-<digits>`. `severity` follows the pattern's test
  priority (`P1` high, `P2` medium, `P3` low, `P4` info); it is the impact band
  if the check fails, and no CVSS vector or score is set. `status` is
  `candidate`: a plan confirms nothing.
- An endpoint with no matching pattern is `status: abstained` with no
  evidence. It is never guessed.

The findings are sealed by `CyberFindingReport::verify_with_scope` into the
report's `finding_report`. That is the
only place the work order is enforced: a missing or untrusted origin, a window
that has not opened or has closed, or any endpoint target outside the allowlist
refuses the whole plan (`BlackboxError::Finding`). With no `ScopeGuard`,
`plan` calls `CyberFindingReport::finalize`, which refuses black-box findings
without a scope. The sealed report echoes the `WorkOrder` and carries the one
RFC 8785 (JCS) `report_sha256`; `CyberBlackboxReport::recheck_scope` delegates
to `CyberFindingReport::recheck_scope` for a deserialized report.

Targets are echoed as supplied (for example `API.Example.com` is not
lowercased); the shared report authorizes them against the allowlist by exact
normalized match.

## Black-box detail

`CyberBlackboxReport` keeps only what is specific to black-box planning:

- `surface_map`: one `AttackSurfaceEntry` per endpoint (target, method, path,
  auth surface, derived surface tags, check time).
- `test_cases`: one `PlannedTestCase` per planned finding, by `finding_id`,
  with the endpoint, parameter, matched surface tag, test priority,
  `owasp_category`, `verification_check` and `expected_safe_behavior`.
- `abstentions`: one `EndpointAbstention` per abstained finding.

The detail has no digest of its own. `verify` re-checks the shared report, then
that every test case and abstention names a sealed finding, that each finding's
location, severity and rationale still agree with its detail, and that no
finding is unaccounted for.
