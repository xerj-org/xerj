//! Attack-surface mapping and corpus-backed test-case planning against
//! authorized targets (`cyber.blackbox`, #2772, #2767, #2769).
//!
//! `xerj_common::cyber_blackbox` is a pure-Rust, network-free planning primitive:
//! it sends no traffic and resolves no DNS names.
//!
//! Findings, evidence and sealing come from the shared schema in
//! [`crate::cyber_finding`]. Every planned test case is a
//! [`CyberFinding`] with `scenario: CyberScenario::Blackbox` and an
//! `Endpoint` location, citing a [`CorpusEvidenceRef`]. An endpoint that matches
//! no corpus pattern becomes an abstained finding instead of a guess. The plan
//! is sealed by [`CyberFindingReport::verify_with_scope`], which is the only
//! place the work order, its window, the origin and every target are checked;
//! with no `ScopeGuard` the plan goes through [`CyberFindingReport::finalize`],
//! which refuses a black-box finding that has no scope.
//!
//! This module keeps only what is specific to black-box planning: the surface
//! map, the OWASP category, the verification check and the abstention index.
//! That detail is bound to the sealed findings by id and re-checked by
//! [`CyberBlackboxReport::verify`].

use crate::cyber_finding::{
    valid_cwe, CorpusEvidenceRef, CyberFinding, CyberFindingReport, CyberScenario, FindingError,
    FindingLocation, FindingSeverity, FindingStatus,
};
use crate::cyber_scope::{InputOrigin, ScopeGuard};
use crate::hub_evidence::{jcs_canonicalize, sha256};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const BLACKBOX_REPORT_VERSION: &str = "xerj-cyber-blackbox/v1";
const MAX_REPORT_BYTES: usize = 8 * 1024 * 1024;
const MAX_ENDPOINTS: usize = 2048;
const MAX_PATTERNS: usize = 4096;
/// Mirrors the shared report's finding limit so a plan fails before it is built.
const MAX_FINDINGS: usize = 10_000;
const MAX_TEXT: usize = 4096;
const MAX_TITLE: usize = 512;
const ABSTENTION_REASON: &str =
    "no corpus pattern matched endpoint surface tags; abstaining rather than guessing";

#[derive(Debug, thiserror::Error)]
pub enum BlackboxError {
    #[error("invalid blackbox target or endpoint: {0}")]
    InvalidEndpoint(&'static str),
    #[error("invalid corpus pattern `{id}`: {reason}")]
    InvalidPattern { id: String, reason: &'static str },
    #[error("invalid blackbox plan: {0}")]
    InvalidPlan(&'static str),
    /// Scope, evidence and seal refusals come from the shared finding report.
    #[error(transparent)]
    Finding(#[from] FindingError),
    #[error("blackbox JSON: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, BlackboxError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthSurface {
    Unauthenticated,
    SessionCookie,
    BearerToken,
    ApiKey,
    MutualTls,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterLocation {
    Path,
    Query,
    Header,
    BodyJson,
    BodyForm,
    Multipart,
}

impl ParameterLocation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Query => "query",
            Self::Header => "header",
            Self::BodyJson => "body_json",
            Self::BodyForm => "body_form",
            Self::Multipart => "multipart",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointParam {
    pub name: String,
    pub location: ParameterLocation,
    /// Optional surface tag such as `id_reference`, `url`, `query_filter`,
    /// `file_path`, `template`, or `prompt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface_tag: Option<String>,
}

impl EndpointParam {
    pub fn validate(&self) -> Result<()> {
        if !valid_token(&self.name, 128) {
            return Err(BlackboxError::InvalidEndpoint(
                "parameter name must be 1..=128 ASCII token characters",
            ));
        }
        if let Some(tag) = &self.surface_tag {
            if !valid_slug(tag, 64) {
                return Err(BlackboxError::InvalidEndpoint(
                    "surface_tag must be 1..=64 ASCII [A-Za-z0-9._:-]",
                ));
            }
        }
        Ok(())
    }
}

/// An observed endpoint supplied by the operator for surface mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedEndpoint {
    pub id: String,
    /// Bare hostname or IP literal (no scheme, port, userinfo, or path).
    pub target: String,
    /// Uppercase HTTP method (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`, `HEAD`).
    pub method: String,
    /// Absolute path starting with `/`, without `..`, query, or fragment.
    pub path: String,
    pub auth_surface: AuthSurface,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<EndpointParam>,
}

impl ObservedEndpoint {
    pub fn validate(&self) -> Result<()> {
        if !valid_slug(&self.id, 128) {
            return Err(BlackboxError::InvalidEndpoint(
                "endpoint id must be 1..=128 ASCII [A-Za-z0-9._:-]",
            ));
        }
        if !valid_line(&self.target)
            || self.target.contains("://")
            || self.target.contains('/')
            || self.target.contains('@')
            || self.target.chars().any(char::is_whitespace)
        {
            return Err(BlackboxError::InvalidEndpoint(
                "endpoint target must be a bare host or IP literal",
            ));
        }
        if !matches!(
            self.method.as_str(),
            "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "HEAD"
        ) {
            return Err(BlackboxError::InvalidEndpoint(
                "endpoint method must be GET, POST, PUT, PATCH, DELETE, OPTIONS, or HEAD",
            ));
        }
        if !valid_endpoint_path(&self.path) {
            return Err(BlackboxError::InvalidEndpoint(
                "endpoint path must start with '/', contain no '..' segments, query, or fragment",
            ));
        }
        if self.parameters.len() > 128 {
            return Err(BlackboxError::InvalidEndpoint(
                "endpoint has too many parameters (max 128)",
            ));
        }
        let mut seen = HashSet::new();
        for p in &self.parameters {
            p.validate()?;
            if !seen.insert((&p.name, p.location)) {
                return Err(BlackboxError::InvalidEndpoint(
                    "duplicate parameter (name, location) on endpoint",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestPriority {
    P1,
    P2,
    P3,
    P4,
}

impl TestPriority {
    /// Impact band of the weakness class if the planned check fails. A planned
    /// case is only ever a candidate and sets no CVSS vector or score.
    pub fn severity(self) -> FindingSeverity {
        match self {
            Self::P1 => FindingSeverity::High,
            Self::P2 => FindingSeverity::Medium,
            Self::P3 => FindingSeverity::Low,
            Self::P4 => FindingSeverity::Info,
        }
    }
}

/// A corpus-backed test pattern used to plan non-destructive black-box checks.
/// Provenance lives in the shared [`CorpusEvidenceRef`]; the rest is
/// black-box-specific.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlackboxPattern {
    pub pattern_id: String,
    /// Corpus record, pin (`pin_sha`), fetch date and optional `PinnedCitation`.
    pub evidence: CorpusEvidenceRef,
    /// `CWE-<digits>` (e.g. `CWE-639`, `CWE-918`, `CWE-89`).
    pub cwe: String,
    /// OWASP category (e.g. `OWASP-API1:2023`, `OWASP-A01:2021`, `OWASP-LLM01:2025`).
    pub owasp_category: String,
    /// Surface tag this pattern targets (e.g. `id_reference`, `url`, `query_filter`,
    /// `file_path`, `unauthenticated_write`, `prompt`).
    pub target_surface_tag: String,
    pub summary: String,
    /// Non-destructive verification check description (never a weaponized exploit).
    pub verification_check: String,
    pub expected_safe_behavior: String,
    pub priority: TestPriority,
}

impl BlackboxPattern {
    pub fn validate(&self) -> Result<()> {
        let bad = |reason: &'static str| {
            Err(BlackboxError::InvalidPattern {
                id: self.pattern_id.clone(),
                reason,
            })
        };
        if !valid_slug(&self.pattern_id, 128) {
            return bad("pattern_id must be 1..=128 ASCII [A-Za-z0-9._:-]");
        }
        if !valid_cwe(&self.cwe) {
            return bad("cwe must be CWE-<positive digits>");
        }
        if !valid_owasp(&self.owasp_category) {
            return bad(
                "owasp_category must start with OWASP- and contain only ASCII slug characters",
            );
        }
        if !valid_slug(&self.target_surface_tag, 64) {
            return bad("target_surface_tag must be 1..=64 ASCII [A-Za-z0-9._:-]");
        }
        if !valid_line(&self.summary)
            || !valid_line(&self.verification_check)
            || !valid_line(&self.expected_safe_behavior)
        {
            return bad("summary, verification_check, and expected_safe_behavior must be non-empty single-line text");
        }
        Ok(())
    }
}

/// One mapped endpoint in the attack surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttackSurfaceEntry {
    pub endpoint_id: String,
    pub target: String,
    pub method: String,
    pub path: String,
    pub auth_surface: AuthSurface,
    pub derived_surface_tags: Vec<String>,
    pub checked_at: String,
}

/// Black-box detail for one planned test case. The case itself is the
/// [`CyberFinding`] named by `finding_id` (location, CWE, evidence, severity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedTestCase {
    pub finding_id: String,
    pub endpoint_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameter: Option<String>,
    pub matched_surface_tag: String,
    pub priority: TestPriority,
    pub owasp_category: String,
    pub verification_check: String,
    pub expected_safe_behavior: String,
}

/// Index of an endpoint that matched no corpus pattern. The abstained
/// [`CyberFinding`] named by `finding_id` carries the same reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointAbstention {
    pub endpoint_id: String,
    pub finding_id: String,
    pub reason: String,
}

/// Black-box surface map and test plan around a sealed [`CyberFindingReport`].
/// The shared report holds the scope echo and the only digest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CyberBlackboxReport {
    pub report_version: String,
    pub plan_id: String,
    pub target_description: String,
    pub surface_map: Vec<AttackSurfaceEntry>,
    pub test_cases: Vec<PlannedTestCase>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub abstentions: Vec<EndpointAbstention>,
    pub finding_report: CyberFindingReport,
}

impl CyberBlackboxReport {
    /// Plan an attack-surface map and prioritized test cases against authorized
    /// endpoints. Sends no network traffic. A missing guard, untrusted origin,
    /// closed window or out-of-scope target refuses the whole plan.
    pub fn plan(
        plan_id: impl Into<String>,
        target_description: impl Into<String>,
        endpoints: &[ObservedEndpoint],
        patterns: &[BlackboxPattern],
        guard: Option<&ScopeGuard>,
        origin: InputOrigin,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let plan_id = plan_id.into();
        let target_description = target_description.into();
        if !valid_slug(&plan_id, 128) {
            return Err(BlackboxError::InvalidPlan(
                "plan_id must be 1..=128 ASCII [A-Za-z0-9._:-]",
            ));
        }
        if !valid_line(&target_description) {
            return Err(BlackboxError::InvalidPlan(
                "target_description must be non-empty single-line text",
            ));
        }
        if endpoints.is_empty() || endpoints.len() > MAX_ENDPOINTS {
            return Err(BlackboxError::InvalidPlan(
                "endpoints must contain 1..=2048 entries",
            ));
        }
        if patterns.len() > MAX_PATTERNS {
            return Err(BlackboxError::InvalidPlan(
                "patterns exceeds maximum count (4096)",
            ));
        }

        let mut seen_ep = HashSet::new();
        for ep in endpoints {
            ep.validate()?;
            if !seen_ep.insert(&ep.id) {
                return Err(BlackboxError::InvalidEndpoint(
                    "duplicate endpoint id in plan",
                ));
            }
        }
        let mut seen_pat = HashSet::new();
        for pat in patterns {
            pat.validate()?;
            if !seen_pat.insert(&pat.pattern_id) {
                return Err(BlackboxError::InvalidPattern {
                    id: pat.pattern_id.clone(),
                    reason: "duplicate pattern_id",
                });
            }
        }

        let checked_at = now.to_rfc3339();
        let mut surface_map = Vec::with_capacity(endpoints.len());
        let mut cases = Vec::new();
        let mut abstained = Vec::new();
        let mut abstentions = Vec::new();

        for ep in endpoints {
            let tags = derive_surface_tags(ep);
            surface_map.push(AttackSurfaceEntry {
                endpoint_id: ep.id.clone(),
                target: ep.target.clone(),
                method: ep.method.clone(),
                path: ep.path.clone(),
                auth_surface: ep.auth_surface,
                derived_surface_tags: tags.iter().map(|(t, _)| t.clone()).collect(),
                checked_at: checked_at.clone(),
            });

            let mut matched_any = false;
            for (tag, param) in &tags {
                for pat in patterns.iter().filter(|p| &p.target_surface_tag == tag) {
                    matched_any = true;
                    if cases.len() >= MAX_FINDINGS {
                        return Err(BlackboxError::InvalidPlan(
                            "plan exceeds the 10000 finding limit",
                        ));
                    }
                    let finding_id = case_id(&ep.id, *param, &pat.pattern_id);
                    let finding = case_finding(&finding_id, ep, *param, pat);
                    let detail = PlannedTestCase {
                        finding_id,
                        endpoint_id: ep.id.clone(),
                        parameter: param.map(|p| p.name.clone()),
                        matched_surface_tag: tag.clone(),
                        priority: pat.priority,
                        owasp_category: pat.owasp_category.clone(),
                        verification_check: pat.verification_check.clone(),
                        expected_safe_behavior: pat.expected_safe_behavior.clone(),
                    };
                    cases.push((detail, finding));
                }
            }

            if !matched_any {
                let finding_id = stable_id(format!("abstain:{}", ep.id), "abstain");
                abstained.push(abstained_finding(&finding_id, ep));
                abstentions.push(EndpointAbstention {
                    endpoint_id: ep.id.clone(),
                    finding_id,
                    reason: ABSTENTION_REASON.into(),
                });
            }
        }

        // Deterministic order: (priority, endpoint_id, finding id).
        cases.sort_by(|(a, af), (b, bf)| {
            a.priority
                .cmp(&b.priority)
                .then_with(|| a.endpoint_id.cmp(&b.endpoint_id))
                .then_with(|| af.id.cmp(&bf.id))
        });
        let (test_cases, mut findings): (Vec<_>, Vec<_>) = cases.into_iter().unzip();
        findings.extend(abstained);

        let finding_report = match guard {
            Some(guard) => CyberFindingReport::verify_with_scope(
                plan_id.clone(),
                findings,
                guard,
                origin,
                now,
            )?,
            None => CyberFindingReport::finalize(plan_id.clone(), findings)?,
        };
        let report = Self {
            report_version: BLACKBOX_REPORT_VERSION.to_string(),
            plan_id,
            target_description,
            surface_map,
            test_cases,
            abstentions,
            finding_report,
        };
        report.to_jcs()?;
        Ok(report)
    }

    /// Re-check the shared report (digest, evidence, scope echo) and that the
    /// black-box detail still describes exactly the sealed findings.
    pub fn verify(&self) -> Result<()> {
        if self.report_version != BLACKBOX_REPORT_VERSION {
            return Err(BlackboxError::InvalidPlan("unsupported report_version"));
        }
        if !valid_slug(&self.plan_id, 128)
            || !valid_line(&self.target_description)
            || self.finding_report.session_id != self.plan_id
        {
            return Err(BlackboxError::InvalidPlan(
                "invalid plan_id or target_description",
            ));
        }
        if self.surface_map.is_empty() {
            return Err(BlackboxError::InvalidPlan("surface_map cannot be empty"));
        }
        self.finding_report.to_jcs()?;
        if self.finding_report.scope.is_none() {
            return Err(FindingError::ScopeRequired {
                scenario: CyberScenario::Blackbox,
            }
            .into());
        }
        self.check_detail()
    }

    fn check_detail(&self) -> Result<()> {
        let findings: HashMap<&str, &CyberFinding> = self
            .finding_report
            .findings
            .iter()
            .map(|f| (f.id.as_str(), f))
            .collect();
        let entries: HashMap<&str, &AttackSurfaceEntry> = self
            .surface_map
            .iter()
            .map(|e| (e.endpoint_id.as_str(), e))
            .collect();
        let mismatch = BlackboxError::InvalidPlan("detail diverges from the sealed findings");
        let mut claimed = HashSet::new();
        for tc in &self.test_cases {
            let (Some(f), Some(entry)) = (
                findings.get(tc.finding_id.as_str()),
                entries.get(tc.endpoint_id.as_str()),
            ) else {
                return Err(mismatch);
            };
            let consistent = claimed.insert(f.id.as_str())
                && f.scenario == CyberScenario::Blackbox
                && !f.abstain
                && f.status == FindingStatus::Candidate
                && f.severity == tc.priority.severity()
                && f.evidence.len() == 1
                && at_entry(f, entry)
                && entry.derived_surface_tags.contains(&tc.matched_surface_tag)
                && [
                    &tc.owasp_category,
                    &tc.verification_check,
                    &tc.expected_safe_behavior,
                ]
                .iter()
                .all(|text| f.rationale.contains(text.as_str()));
            if !consistent {
                return Err(mismatch);
            }
        }
        for ab in &self.abstentions {
            let (Some(f), Some(entry)) = (
                findings.get(ab.finding_id.as_str()),
                entries.get(ab.endpoint_id.as_str()),
            ) else {
                return Err(mismatch);
            };
            if !(claimed.insert(f.id.as_str())
                && f.scenario == CyberScenario::Blackbox
                && f.abstain
                && f.rationale == ab.reason
                && at_entry(f, entry))
            {
                return Err(mismatch);
            }
        }
        if claimed.len() != findings.len() {
            return Err(mismatch);
        }
        Ok(())
    }

    /// Re-authorize a deserialized report against the caller's live
    /// `ScopeGuard`; the check itself is the shared report's.
    pub fn recheck_scope(
        &self,
        guard: &ScopeGuard,
        origin: InputOrigin,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.verify()?;
        self.finding_report.recheck_scope(guard, origin, now)?;
        Ok(())
    }

    pub fn to_jcs(&self) -> Result<Vec<u8>> {
        self.verify()?;
        let out = jcs_canonicalize(self)
            .map_err(|_| BlackboxError::InvalidPlan("canonicalization failed"))?;
        if out.len() > MAX_REPORT_BYTES {
            return Err(BlackboxError::InvalidPlan("report exceeds size limit"));
        }
        Ok(out)
    }

    pub fn verify_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_REPORT_BYTES {
            return Err(BlackboxError::InvalidPlan("report exceeds size limit"));
        }
        let report: Self = serde_json::from_slice(bytes)?;
        report.verify()?;
        Ok(report)
    }
}

fn at_entry(finding: &CyberFinding, entry: &AttackSurfaceEntry) -> bool {
    matches!(
        &finding.location,
        FindingLocation::Endpoint { target, method, path }
            if target == &entry.target
                && method.as_deref() == Some(entry.method.as_str())
                && path == &entry.path
    )
}

fn endpoint_location(ep: &ObservedEndpoint) -> FindingLocation {
    FindingLocation::Endpoint {
        target: ep.target.clone(),
        method: Some(ep.method.clone()),
        path: ep.path.clone(),
    }
}

fn case_finding(
    id: &str,
    ep: &ObservedEndpoint,
    param: Option<&EndpointParam>,
    pat: &BlackboxPattern,
) -> CyberFinding {
    let on = match param {
        Some(p) => format!("{} parameter `{}`", p.location.as_str(), p.name),
        None => "the endpoint".to_string(),
    };
    CyberFinding {
        id: id.to_string(),
        scenario: CyberScenario::Blackbox,
        title: truncate(
            format!("{} {}: {}", ep.method, ep.path, pat.summary),
            MAX_TITLE,
        ),
        cwe: Some(pat.cwe.clone()),
        location: endpoint_location(ep),
        severity: pat.priority.severity(),
        cvss_vector: None,
        cvss_score: None,
        evidence: vec![pat.evidence.clone()],
        status: FindingStatus::Candidate,
        confidence: None,
        abstain: false,
        rationale: format!(
            "{owasp} ({cwe}): {summary} Planned check on {on} ({tag}): {check} Expected safe behavior: {expected} Planning only: no traffic is sent and no weakness is confirmed.",
            owasp = pat.owasp_category,
            cwe = pat.cwe,
            summary = pat.summary,
            tag = pat.target_surface_tag,
            check = pat.verification_check,
            expected = pat.expected_safe_behavior,
        ),
    }
}

fn abstained_finding(id: &str, ep: &ObservedEndpoint) -> CyberFinding {
    CyberFinding {
        id: id.to_string(),
        scenario: CyberScenario::Blackbox,
        title: truncate(
            format!("{} {}: no corpus pattern matched", ep.method, ep.path),
            MAX_TITLE,
        ),
        cwe: None,
        location: endpoint_location(ep),
        severity: FindingSeverity::Info,
        cvss_vector: None,
        cvss_score: None,
        evidence: Vec::new(),
        status: FindingStatus::Abstained,
        confidence: None,
        abstain: true,
        rationale: ABSTENTION_REASON.into(),
    }
}

fn truncate(text: String, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn valid_finding_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// Readable id when it fits the shared id alphabet and length, otherwise a
/// stable digest of it, so distinct cases never share an id.
fn stable_id(readable: String, prefix: &str) -> String {
    if valid_finding_id(&readable) {
        readable
    } else {
        format!("{prefix}-{}", &sha256(readable.as_bytes())[..24])
    }
}

fn case_id(endpoint_id: &str, param: Option<&EndpointParam>, pattern_id: &str) -> String {
    let readable = match param {
        Some(p) => format!(
            "case:{endpoint_id}:{}:{}:{pattern_id}",
            p.location.as_str(),
            p.name
        ),
        None => format!("case:{endpoint_id}:{pattern_id}"),
    };
    stable_id(readable, "case")
}

fn derive_surface_tags(ep: &ObservedEndpoint) -> Vec<(String, Option<&EndpointParam>)> {
    let mut out = Vec::new();
    if ep.auth_surface == AuthSurface::Unauthenticated
        && matches!(ep.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE")
    {
        out.push(("unauthenticated_mutation".to_string(), None));
    }
    for p in &ep.parameters {
        if let Some(tag) = &p.surface_tag {
            out.push((tag.clone(), Some(p)));
        } else {
            let lower = p.name.to_ascii_lowercase();
            let inferred = if lower == "id" || lower.ends_with("_id") || lower.ends_with("id") {
                Some("id_reference")
            } else if lower.contains("url")
                || lower.contains("uri")
                || lower.contains("webhook")
                || lower.contains("callback")
            {
                Some("url_fetch")
            } else if lower.contains("path") || lower.contains("file") {
                Some("file_path")
            } else if lower.contains("prompt") || lower.contains("instruction") {
                Some("prompt_input")
            } else {
                None
            };
            if let Some(tag) = inferred {
                out.push((tag.to_string(), Some(p)));
            }
        }
    }
    out
}

fn valid_slug(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn valid_token(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'[' | b']'))
}

fn valid_line(s: &str) -> bool {
    let trimmed = s.trim();
    !trimmed.is_empty() && s.len() <= MAX_TEXT && !s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn valid_endpoint_path(path: &str) -> bool {
    if !path.starts_with('/')
        || path.len() > 1024
        || path.contains('?')
        || path.contains('#')
        || path.contains('\\')
        || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2e%2e") || lower.contains("%2f") || lower.contains("%5c") {
        return false;
    }
    !path.split('/').any(|seg| seg == "..")
}

fn valid_owasp(cat: &str) -> bool {
    cat.starts_with("OWASP-") && valid_slug(cat, 64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cyber_finding::EvidenceKind;
    use crate::cyber_scope::{ScopeError, WorkOrder};
    use chrono::TimeZone;

    fn sample_guard() -> (ScopeGuard, DateTime<Utc>) {
        let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
        let t1 = Utc.with_ymd_and_hms(2026, 11, 15, 0, 0, 0).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 11, 10, 12, 0, 0).unwrap();
        let g = ScopeGuard::from_work_order(
            Some(WorkOrder {
                id: "wo-bb-2026".into(),
                authorization: "Signed Pentest ROE #2026-11".into(),
                targets: vec!["api.staging.example.com".into(), "10.20.0.0/24".into()],
                not_before: t0,
                expires_at: t1,
            }),
            InputOrigin::AuthorizedControlPlane,
        )
        .unwrap();
        (g, now)
    }

    fn evidence(record_id: &str, pin: char) -> CorpusEvidenceRef {
        CorpusEvidenceRef {
            corpus: "owasp-api-patterns".into(),
            record_id: record_id.into(),
            kind: EvidenceKind::Pattern,
            pin_sha: pin.to_string().repeat(40),
            fetched_at: "2026-11-05".into(),
            pinned_citation: None,
        }
    }

    fn sample_patterns() -> Vec<BlackboxPattern> {
        vec![
            BlackboxPattern {
                pattern_id: "pat-bola-id".into(),
                evidence: evidence("API1-2023-BOLA", 'a'),
                cwe: "CWE-639".into(),
                owasp_category: "OWASP-API1:2023".into(),
                target_surface_tag: "id_reference".into(),
                summary: "Object-level authorization check on resource identifiers".into(),
                verification_check: "Replay request with a second test tenant's resource identifier using two authorized test accounts".into(),
                expected_safe_behavior: "Server returns 403 Forbidden or 404 Not Found without leaking cross-tenant fields".into(),
                priority: TestPriority::P1,
            },
            BlackboxPattern {
                pattern_id: "pat-ssrf-webhook".into(),
                evidence: evidence("API7-2023-SSRF", 'b'),
                cwe: "CWE-918".into(),
                owasp_category: "OWASP-API7:2023".into(),
                target_surface_tag: "url_fetch".into(),
                summary: "Outbound URL parameter allowlist and loopback/metadata refusal".into(),
                verification_check: "Verify webhook configuration rejects non-HTTPS schemes and RFC 1918 / link-local literals at validation time".into(),
                expected_safe_behavior: "Server refuses disallowed schemes and internal addresses with 400 Bad Request before connecting".into(),
                priority: TestPriority::P1,
            },
        ]
    }

    fn orders_endpoint() -> ObservedEndpoint {
        ObservedEndpoint {
            id: "ep-orders".into(),
            target: "api.staging.example.com".into(),
            method: "GET".into(),
            path: "/v1/orders".into(),
            auth_surface: AuthSurface::BearerToken,
            parameters: vec![EndpointParam {
                name: "order_id".into(),
                location: ParameterLocation::Query,
                surface_tag: None,
            }],
        }
    }

    fn sample_endpoints() -> Vec<ObservedEndpoint> {
        vec![
            orders_endpoint(),
            ObservedEndpoint {
                id: "ep-webhook".into(),
                target: "10.20.0.15".into(),
                method: "POST".into(),
                path: "/v1/webhooks".into(),
                auth_surface: AuthSurface::BearerToken,
                parameters: vec![EndpointParam {
                    name: "callback_url".into(),
                    location: ParameterLocation::BodyJson,
                    surface_tag: None,
                }],
            },
            ObservedEndpoint {
                id: "ep-health".into(),
                target: "api.staging.example.com".into(),
                method: "GET".into(),
                path: "/healthz".into(),
                auth_surface: AuthSurface::Unauthenticated,
                parameters: vec![],
            },
        ]
    }

    fn plan(
        endpoints: &[ObservedEndpoint],
        patterns: &[BlackboxPattern],
        guard: Option<&ScopeGuard>,
        origin: InputOrigin,
        now: DateTime<Utc>,
    ) -> Result<CyberBlackboxReport> {
        CyberBlackboxReport::plan(
            "plan-staging-2026",
            "Staging API surface mapping",
            endpoints,
            patterns,
            guard,
            origin,
            now,
        )
    }

    const TRUSTED: InputOrigin = InputOrigin::AuthorizedControlPlane;

    #[test]
    fn missing_scope_untrusted_origin_expired_window_and_out_of_scope_targets_fail_closed() {
        let (guard, now) = sample_guard();
        let endpoints = vec![orders_endpoint()];
        let patterns = sample_patterns();

        assert!(matches!(
            plan(&endpoints, &patterns, None, TRUSTED, now),
            Err(BlackboxError::Finding(FindingError::ScopeRequired {
                scenario: CyberScenario::Blackbox
            }))
        ));
        assert!(matches!(
            plan(
                &endpoints,
                &patterns,
                Some(&guard),
                InputOrigin::UntrustedRepository,
                now
            ),
            Err(BlackboxError::Finding(FindingError::ScopeWindow(
                ScopeError::UntrustedInput
            )))
        ));
        let expired = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        assert!(matches!(
            plan(&endpoints, &patterns, Some(&guard), TRUSTED, expired),
            Err(BlackboxError::Finding(FindingError::ScopeWindow(
                ScopeError::Expired
            )))
        ));
        let early = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
        assert!(matches!(
            plan(&endpoints, &patterns, Some(&guard), TRUSTED, early),
            Err(BlackboxError::Finding(FindingError::ScopeWindow(
                ScopeError::NotYetValid
            )))
        ));
        let out_of_scope = vec![ObservedEndpoint {
            id: "ep-evil".into(),
            target: "prod.example.com".into(),
            ..orders_endpoint()
        }];
        assert!(matches!(
            plan(&out_of_scope, &patterns, Some(&guard), TRUSTED, now),
            Err(BlackboxError::Finding(FindingError::Scope {
                source: ScopeError::OutOfScope,
                ..
            }))
        ));
    }

    #[test]
    fn authorized_plan_emits_shared_findings_and_keeps_only_blackbox_detail() {
        let (guard, now) = sample_guard();
        let report = plan(
            &sample_endpoints(),
            &sample_patterns(),
            Some(&guard),
            TRUSTED,
            now,
        )
        .unwrap();

        assert_eq!(report.surface_map.len(), 3);
        assert_eq!(report.test_cases.len(), 2);
        assert_eq!(report.abstentions.len(), 1);
        assert_eq!(report.abstentions[0].endpoint_id, "ep-health");
        assert_eq!(report.finding_report.findings.len(), 3);

        for tc in &report.test_cases {
            let f = report
                .finding_report
                .findings
                .iter()
                .find(|f| f.id == tc.finding_id)
                .unwrap();
            assert_eq!(f.scenario, CyberScenario::Blackbox);
            assert_eq!(f.status, FindingStatus::Candidate);
            assert!(f.cwe.as_deref().is_some_and(|c| c.starts_with("CWE-")));
            assert!(tc.owasp_category.starts_with("OWASP-"));
            assert_eq!(f.evidence.len(), 1);
            assert_eq!(f.evidence[0].kind, EvidenceKind::Pattern);
            assert_eq!(f.evidence[0].pin_sha.len(), 40);
            assert!(matches!(f.location, FindingLocation::Endpoint { .. }));
        }
        let abstained = report
            .finding_report
            .findings
            .iter()
            .find(|f| f.id == report.abstentions[0].finding_id)
            .unwrap();
        assert!(abstained.abstain);
        assert_eq!(abstained.status, FindingStatus::Abstained);
        assert!(abstained.evidence.is_empty());

        // The scope echo and digest are the shared report's, not a copy.
        let scope = report.finding_report.scope.as_ref().unwrap();
        assert_eq!(scope.id, "wo-bb-2026");
        let jcs = report.to_jcs().unwrap();
        let verified = CyberBlackboxReport::verify_json(&jcs).unwrap();
        assert_eq!(
            verified.finding_report.report_sha256,
            report.finding_report.report_sha256
        );
        verified.recheck_scope(&guard, TRUSTED, now).unwrap();
        CyberFindingReport::verify_json(&report.finding_report.to_jcs().unwrap()).unwrap();
    }

    #[test]
    fn shared_report_enforces_scope_on_recheck_and_evidence_dates_on_plan() {
        let (guard, now) = sample_guard();
        let report = plan(
            &sample_endpoints(),
            &sample_patterns(),
            Some(&guard),
            TRUSTED,
            now,
        )
        .unwrap();
        let narrower = ScopeGuard::from_work_order(
            Some(WorkOrder {
                id: "wo-other".into(),
                authorization: "Different engagement".into(),
                targets: vec!["api.staging.example.com".into()],
                not_before: Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap(),
                expires_at: Utc.with_ymd_and_hms(2026, 11, 15, 0, 0, 0).unwrap(),
            }),
            TRUSTED,
        )
        .unwrap();
        assert!(matches!(
            report.recheck_scope(&narrower, TRUSTED, now),
            Err(BlackboxError::Finding(FindingError::ScopeMismatch))
        ));

        let mut patterns = sample_patterns();
        patterns[0].evidence.fetched_at = "yesterday".into();
        assert!(matches!(
            plan(&[orders_endpoint()], &patterns, Some(&guard), TRUSTED, now),
            Err(BlackboxError::Finding(FindingError::Invalid { .. }))
        ));
    }

    #[test]
    fn detail_must_stay_bound_to_the_sealed_findings() {
        let (guard, now) = sample_guard();
        let report = plan(
            &sample_endpoints(),
            &sample_patterns(),
            Some(&guard),
            TRUSTED,
            now,
        )
        .unwrap();

        let mut swapped = report.clone();
        swapped.test_cases[0].verification_check = "Run a different check".into();
        assert!(matches!(
            swapped.verify(),
            Err(BlackboxError::InvalidPlan(_))
        ));

        let mut dropped = report.clone();
        dropped.abstentions.clear();
        assert!(dropped.verify().is_err());

        let mut tampered = report.clone();
        tampered.finding_report.findings[0].severity = FindingSeverity::Info;
        assert!(matches!(
            tampered.verify(),
            Err(BlackboxError::Finding(FindingError::DigestMismatch))
        ));

        let mut unscoped = report.clone();
        unscoped.finding_report.scope = None;
        assert!(unscoped.verify().is_err());

        let text = String::from_utf8(report.to_jcs().unwrap()).unwrap();
        let duplicated = text.replacen(
            "\"plan_id\":",
            "\"plan_id\":\"plan-staging-2026\",\"plan_id\":",
            1,
        );
        assert!(CyberBlackboxReport::verify_json(duplicated.as_bytes()).is_err());
    }

    #[test]
    fn long_or_unusual_case_ids_stay_unique_and_valid() {
        let (guard, now) = sample_guard();
        let long_pattern = |n: usize| BlackboxPattern {
            pattern_id: format!("pat-{n}-{}", "x".repeat(110)),
            target_surface_tag: "id_reference".into(),
            ..sample_patterns().remove(0)
        };
        let report = plan(
            &[ObservedEndpoint {
                parameters: vec![EndpointParam {
                    name: "items[0].id".into(),
                    location: ParameterLocation::BodyJson,
                    surface_tag: None,
                }],
                ..orders_endpoint()
            }],
            &[long_pattern(1), long_pattern(2)],
            Some(&guard),
            TRUSTED,
            now,
        )
        .unwrap();
        let ids: HashSet<_> = report
            .finding_report
            .findings
            .iter()
            .map(|f| &f.id)
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(report
            .finding_report
            .findings
            .iter()
            .all(|f| f.id.starts_with("case-")));
    }
}
