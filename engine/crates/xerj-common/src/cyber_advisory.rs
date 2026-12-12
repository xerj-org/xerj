//! Evidence-resolved vulnerability context and citation-checked advisories
//! (`cyber.cve_context`, `cyber.advisory`, #2776, #2767, #2769).
//!
//! Scores come from [`crate::cyber_score`]: the CVSS score is computed from the
//! cited record's vector ([`CvssEvaluation`]), and EPSS and KEV context is a
//! [`ThreatIntelField`] that either carries corpus provenance (`source_corpus`,
//! `pin_sha`, `fetched_at`) or states that it is absent. A bare score,
//! probability or flag is not accepted.
//!
//! The advisory's findings come from [`crate::cyber_finding`]: one
//! [`CyberFinding`] with `scenario: Advisory` per cited affected-code span,
//! sealed by [`CyberFindingReport::finalize`].

use crate::cyber_finding::{
    valid_cwe, CorpusEvidenceRef, CyberFinding, CyberFindingReport, CyberScenario, EvidenceKind,
    FindingError, FindingLocation, FindingSeverity, FindingStatus,
};
use crate::cyber_score::{
    CvssEvaluation, CvssSeverity, EpssData, KevData, ScoreError, ThreatIntelField,
};
use crate::hub_evidence::{sha256, PinnedCitation};
use serde::{Deserialize, Serialize};

const VERSION: &str = "xerj-cyber-advisory/v1";
const MAX_REPORT_BYTES: usize = 4 * 1024 * 1024;
const MAX_TITLE: usize = 512;
const MAX_RATIONALE: usize = 4096;
const BANNED_PHRASES: &[&str] = &[
    "todo",
    "tbd",
    "lorem ipsum",
    "insert here",
    "placeholder",
    "as an ai",
    "world-class",
    "best-in-class",
    "synerg",
    "cutting-edge",
    "comprehensive solution",
];

#[derive(Debug, thiserror::Error)]
pub enum AdvisoryError {
    #[error("unknown or malformed advisory identifier: {0}")]
    UnknownAdvisoryId(String),
    #[error("invalid advisory data: {0}")]
    Invalid(&'static str),
    #[error("advisory citation check failed: {0}")]
    CitationCheckFailed(&'static str),
    /// A CVSS vector, EPSS or KEV value the shared scoring module refuses.
    #[error(transparent)]
    Score(#[from] ScoreError),
    /// Evidence or location the shared finding schema refuses.
    #[error(transparent)]
    Finding(#[from] FindingError),
    #[error("advisory JSON: {0}")]
    Json(#[from] serde_json::Error),
}

fn require(ok: bool, reason: &'static str) -> Result<(), AdvisoryError> {
    if ok {
        Ok(())
    } else {
        Err(AdvisoryError::Invalid(reason))
    }
}

fn citation_failure(reason: &'static str) -> AdvisoryError {
    AdvisoryError::CitationCheckFailed(reason)
}
fn canonical<T: Serialize>(value: &T) -> Result<Vec<u8>, AdvisoryError> {
    Ok(serde_json_canonicalizer::to_vec(value)?)
}
fn lower_hex(input: &str, len: usize) -> bool {
    input.len() == len
        && input
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn identifier(id: &str) -> bool {
    if let Some(rest) = id.strip_prefix("CVE-") {
        let mut parts = rest.split('-');
        let year = parts.next().unwrap_or("");
        let number = parts.next().unwrap_or("");
        return year.len() == 4
            && year.bytes().all(|b| b.is_ascii_digit())
            && number.len() >= 4
            && number.bytes().all(|b| b.is_ascii_digit())
            && parts.next().is_none();
    }
    if let Some(rest) = id.strip_prefix("GHSA-") {
        let parts: Vec<_> = rest.split('-').collect();
        return parts.len() == 3
            && parts.iter().all(|part| {
                part.len() == 4
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            });
    }
    false
}

fn one_line(text: &str, max_chars: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvisoryCitation {
    pub corpus: String,
    pub record_id: String,
    pub pin_sha: String,
    pub fetched_at: String,
    pub pinned_citation: PinnedCitation,
}

impl AdvisoryCitation {
    pub fn reference(&self) -> String {
        format!(
            "[{}:{}@{}]",
            self.corpus,
            self.record_id,
            &self.pin_sha[..8]
        )
    }

    fn evidence(&self, kind: EvidenceKind) -> CorpusEvidenceRef {
        CorpusEvidenceRef {
            corpus: self.corpus.clone(),
            record_id: self.record_id.clone(),
            kind,
            pin_sha: self.pin_sha.clone(),
            fetched_at: self.fetched_at.clone(),
            pinned_citation: Some(self.pinned_citation.clone()),
        }
    }

    fn validate(&self) -> Result<(), AdvisoryError> {
        require(
            !self.corpus.trim().is_empty()
                && !self.record_id.trim().is_empty()
                && lower_hex(&self.pin_sha, 40)
                && self.pin_sha == self.pinned_citation.commit
                && !self.fetched_at.trim().is_empty(),
            "invalid advisory citation",
        )?;
        // The shared finding schema is the one validator for evidence: fetch
        // date format, pin and pinned-citation agreement.
        probe(self.evidence(EvidenceKind::Advisory)).validate()?;
        Ok(())
    }
}

/// A throwaway finding that carries `evidence`, so the shared schema validates it.
fn probe(evidence: CorpusEvidenceRef) -> CyberFinding {
    CyberFinding {
        id: "evidence-probe".into(),
        scenario: CyberScenario::Advisory,
        title: "evidence probe".into(),
        cwe: None,
        location: FindingLocation::SourceSpan {
            file: "probe.rs".into(),
            line_start: 1,
            line_end: 1,
            sink: None,
            taint_source: None,
        },
        severity: FindingSeverity::Info,
        cvss_vector: None,
        cvss_score: None,
        evidence: vec![evidence],
        status: FindingStatus::Candidate,
        confidence: None,
        abstain: false,
        rationale: "evidence probe".into(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionEvidence {
    pub value: String,
    pub citation: AdvisoryCitation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AffectedCode {
    pub file: String,
    pub line_start: u64,
    pub line_end: u64,
    pub symbol: Option<String>,
    pub citation: AdvisoryCitation,
}

impl AffectedCode {
    pub fn location(&self) -> String {
        match &self.symbol {
            Some(symbol) => format!(
                "{}:{}-{} ({})",
                self.file, self.line_start, self.line_end, symbol
            ),
            None => format!("{}:{}-{}", self.file, self.line_start, self.line_end),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixCommit {
    pub commit: String,
    pub citation: AdvisoryCitation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimilarPastBug {
    pub advisory_id: String,
    pub summary: String,
    pub cwe: Option<String>,
    pub citation: AdvisoryCitation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvisoryCorpusRecord {
    pub advisory_id: String,
    pub aliases: Vec<String>,
    pub corpus: String,
    pub record_id: String,
    pub summary: String,
    pub impact: String,
    pub cwe: Option<String>,
    /// CVSS vector recorded in this corpus record. The score is computed from
    /// it by `cyber_score`; a score is never taken on trust.
    pub cvss_vector: Option<String>,
    pub affected_versions: Vec<String>,
    pub patched_versions: Vec<String>,
    pub affected_code: Vec<AffectedCode>,
    pub fix_commit: Option<String>,
    pub similar_past_bugs: Vec<SimilarPastBug>,
    pub workarounds: Vec<String>,
    pub citation: AdvisoryCitation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CveContext {
    pub advisory_id: String,
    pub aliases: Vec<String>,
    pub cwe: Option<String>,
    pub cvss_vector: Option<String>,
    pub summary: String,
    pub impact: String,
    pub affected_versions: Vec<VersionEvidence>,
    pub patched_versions: Vec<VersionEvidence>,
    pub affected_code: Vec<AffectedCode>,
    pub fix_commit: Option<FixCommit>,
    pub similar_past_bugs: Vec<SimilarPastBug>,
    pub workarounds: Vec<String>,
    pub citations: Vec<AdvisoryCitation>,
}

impl CveContext {
    pub fn resolve(
        requested_id: &str,
        records: &[AdvisoryCorpusRecord],
    ) -> Result<Self, AdvisoryError> {
        let trimmed = requested_id.trim();
        let normalized = if trimmed
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GHSA-"))
        {
            format!("GHSA-{}", trimmed[5..].to_ascii_lowercase())
        } else {
            trimmed.to_ascii_uppercase()
        };
        if !identifier(&normalized) {
            return Err(AdvisoryError::UnknownAdvisoryId(requested_id.into()));
        }
        let record = records
            .iter()
            .find(|record| {
                record.advisory_id.eq_ignore_ascii_case(&normalized)
                    || record
                        .aliases
                        .iter()
                        .any(|alias| alias.eq_ignore_ascii_case(&normalized))
            })
            .ok_or_else(|| AdvisoryError::UnknownAdvisoryId(requested_id.into()))?;
        record.validate()?;
        let wrap_versions = |values: &[String]| {
            values
                .iter()
                .map(|value| VersionEvidence {
                    value: value.clone(),
                    citation: record.citation.clone(),
                })
                .collect()
        };
        let context = Self {
            advisory_id: record.advisory_id.clone(),
            aliases: record.aliases.clone(),
            cwe: record.cwe.clone(),
            cvss_vector: record.cvss_vector.clone(),
            summary: record.summary.clone(),
            impact: record.impact.clone(),
            affected_versions: wrap_versions(&record.affected_versions),
            patched_versions: wrap_versions(&record.patched_versions),
            affected_code: record.affected_code.clone(),
            fix_commit: record.fix_commit.as_ref().map(|commit| FixCommit {
                commit: commit.clone(),
                citation: record.citation.clone(),
            }),
            similar_past_bugs: record.similar_past_bugs.clone(),
            workarounds: record.workarounds.clone(),
            citations: deduplicate_citations(
                std::iter::once(record.citation.clone())
                    .chain(record.affected_code.iter().map(|v| v.citation.clone()))
                    .chain(record.similar_past_bugs.iter().map(|v| v.citation.clone())),
            ),
        };
        context.validate()?;
        Ok(context)
    }

    /// CVE identifiers this context answers to: the advisory id and its aliases.
    fn cve_ids(&self) -> impl Iterator<Item = &str> {
        std::iter::once(&self.advisory_id)
            .chain(&self.aliases)
            .map(String::as_str)
            .filter(|id| id.starts_with("CVE-"))
    }

    fn validate(&self) -> Result<(), AdvisoryError> {
        require(
            identifier(&self.advisory_id)
                && !self.summary.trim().is_empty()
                && !self.impact.trim().is_empty()
                && !self.citations.is_empty(),
            "invalid CVE context",
        )?;
        require(
            self.cwe.as_deref().is_none_or(valid_cwe),
            "cwe must be CWE-<digits>",
        )?;
        if let Some(vector) = &self.cvss_vector {
            CvssEvaluation::parse(vector)?;
        }
        for citation in &self.citations {
            citation.validate()?;
        }
        let references: Vec<_> = self
            .citations
            .iter()
            .map(AdvisoryCitation::reference)
            .collect();
        for value in self.affected_versions.iter().chain(&self.patched_versions) {
            value.citation.validate()?;
            require(
                !value.value.trim().is_empty() && references.contains(&value.citation.reference()),
                "version missing context citation",
            )?;
        }
        for location in &self.affected_code {
            location.citation.validate()?;
            require(
                !location.file.trim().is_empty()
                    && location.line_start > 0
                    && location.line_start <= location.line_end
                    && references.contains(&location.citation.reference()),
                "invalid affected code location",
            )?;
        }
        if let Some(fix) = &self.fix_commit {
            fix.citation.validate()?;
            require(
                lower_hex(&fix.commit, 40) && references.contains(&fix.citation.reference()),
                "invalid fix commit",
            )?;
        }
        for bug in &self.similar_past_bugs {
            bug.citation.validate()?;
            require(
                !bug.advisory_id.trim().is_empty()
                    && !bug.summary.trim().is_empty()
                    && bug.cwe.as_deref().is_none_or(valid_cwe)
                    && references.contains(&bug.citation.reference()),
                "invalid similar bug",
            )?;
        }
        Ok(())
    }
}

impl AdvisoryCorpusRecord {
    fn validate(&self) -> Result<(), AdvisoryError> {
        require(
            identifier(&self.advisory_id)
                && self.aliases.iter().all(|id| identifier(id))
                && !self.summary.trim().is_empty()
                && !self.impact.trim().is_empty()
                && self.corpus == self.citation.corpus
                && self.record_id == self.citation.record_id,
            "invalid advisory corpus record",
        )?;
        self.citation.validate()?;
        if let Some(commit) = &self.fix_commit {
            require(
                lower_hex(commit, 40),
                "fix commit must be a full lowercase SHA",
            )?;
        }
        Ok(())
    }
}

fn deduplicate_citations(
    items: impl IntoIterator<Item = AdvisoryCitation>,
) -> Vec<AdvisoryCitation> {
    let mut result = Vec::new();
    for item in items {
        if !result
            .iter()
            .any(|known: &AdvisoryCitation| known.reference() == item.reference())
        {
            result.push(item);
        }
    }
    result.sort_by_key(AdvisoryCitation::reference);
    result
}

/// Reference a threat-intelligence value by the corpus it was read from, in the
/// same `[corpus:record@pin8]` form as an [`AdvisoryCitation`].
fn threat_reference(corpus: &str, cve_id: &str, pin_sha: &str) -> String {
    format!(
        "[{corpus}:{cve_id}@{}]",
        pin_sha.get(..8).unwrap_or(pin_sha)
    )
}

fn threat_references(advisory: &CyberAdvisory) -> Vec<String> {
    let mut refs = Vec::new();
    if let ThreatIntelField::Present(epss) = &advisory.epss {
        refs.push(threat_reference(
            &epss.source_corpus,
            &epss.cve_id,
            &epss.pin_sha,
        ));
    }
    if let ThreatIntelField::Present(kev) = &advisory.kev {
        refs.push(threat_reference(
            &kev.source_corpus,
            &kev.cve_id,
            &kev.pin_sha,
        ));
    }
    refs
}

fn severity_word(severity: CvssSeverity) -> &'static str {
    match severity {
        CvssSeverity::None => "none",
        CvssSeverity::Low => "low",
        CvssSeverity::Medium => "medium",
        CvssSeverity::High => "high",
        CvssSeverity::Critical => "critical",
    }
}

fn validate_absent_reason(reason: &str) -> Result<(), AdvisoryError> {
    require(
        !reason.trim().is_empty()
            && reason.chars().count() <= 256
            && !reason
                .chars()
                .any(|c| c.is_control() || c == '[' || c == ']'),
        "absent threat-intel reason must be short single-line text without brackets",
    )
}

fn validate_threat_intel(
    cve_ids: &[&str],
    epss: &ThreatIntelField<EpssData>,
    kev: &ThreatIntelField<KevData>,
) -> Result<(), AdvisoryError> {
    match epss {
        ThreatIntelField::Present(data) => {
            data.validate()?;
            require(
                cve_ids.contains(&data.cve_id.as_str()),
                "EPSS cve_id does not belong to the advisory",
            )?;
        }
        ThreatIntelField::Absent { reason } => validate_absent_reason(reason)?,
    }
    match kev {
        ThreatIntelField::Present(data) => {
            data.validate()?;
            require(
                cve_ids.contains(&data.cve_id.as_str()),
                "KEV cve_id does not belong to the advisory",
            )?;
        }
        ThreatIntelField::Absent { reason } => validate_absent_reason(reason)?,
    }
    Ok(())
}

fn score_lines(
    cvss: Option<&CvssEvaluation>,
    epss: &ThreatIntelField<EpssData>,
    kev: &ThreatIntelField<KevData>,
    primary: &str,
) -> Vec<String> {
    let cvss_line = match cvss {
        Some(evaluation) => {
            let version = match evaluation {
                CvssEvaluation::V31(_) => "3.1",
                CvssEvaluation::V40(_) => "4.0",
            };
            format!(
                "CVSS {version} vector {} scores {:.1} ({}), computed from that vector. {primary}",
                evaluation.vector(),
                evaluation.effective_score(),
                severity_word(evaluation.effective_severity()),
            )
        }
        None => format!(
            "No CVSS vector is recorded in the cited record, so no score is stated. {primary}"
        ),
    };
    let epss_line = match epss {
        ThreatIntelField::Present(data) => format!(
            "EPSS {:.4} (percentile {:.4}) for {} from corpus {} pinned at {} and fetched {}. {}",
            data.score,
            data.percentile,
            data.cve_id,
            data.source_corpus,
            &data.pin_sha[..8],
            data.fetched_at,
            threat_reference(&data.source_corpus, &data.cve_id, &data.pin_sha),
        ),
        ThreatIntelField::Absent { reason } => format!("EPSS is absent: {reason}. {primary}"),
    };
    let kev_line = match kev {
        ThreatIntelField::Present(data) => {
            let listing = if data.in_kev {
                format!(
                    "KEV lists {} (added {}{})",
                    data.cve_id,
                    data.date_added
                        .as_deref()
                        .unwrap_or("on an unrecorded date"),
                    data.due_date
                        .as_deref()
                        .map(|due| format!(", due {due}"))
                        .unwrap_or_default(),
                )
            } else {
                format!("KEV does not list {}", data.cve_id)
            };
            format!(
                "{listing} per corpus {} pinned at {} and fetched {}. {}",
                data.source_corpus,
                &data.pin_sha[..8],
                data.fetched_at,
                threat_reference(&data.source_corpus, &data.cve_id, &data.pin_sha),
            )
        }
        ThreatIntelField::Absent { reason } => format!("KEV is absent: {reason}. {primary}"),
    };
    vec![cvss_line, epss_line, kev_line]
}

/// One advisory finding per cited affected-code span. A record that cites no
/// affected code yields no finding: a location is never invented.
fn advisory_findings(
    context: &CveContext,
    cvss: Option<&CvssEvaluation>,
) -> Result<Vec<CyberFinding>, AdvisoryError> {
    let (severity, score, vector, severity_note) = match cvss {
        Some(evaluation) => (
            FindingSeverity::from_score(evaluation.effective_score()),
            Some(evaluation.effective_score()),
            Some(evaluation.vector().to_string()),
            format!(
                "Severity follows the CVSS score {:.1} computed from the cited vector.",
                evaluation.effective_score()
            ),
        ),
        None => (
            FindingSeverity::Info,
            None,
            None,
            "Severity is not assessed: the cited record has no CVSS vector.".to_string(),
        ),
    };
    let rationale: String = format!(
        "{} The cited record lists this location as affected; this restates the advisory and does not verify any target. {severity_note}",
        one_line(&context.impact, MAX_RATIONALE - 512)
    );
    let mut findings = Vec::with_capacity(context.affected_code.len());
    for (index, code) in context.affected_code.iter().enumerate() {
        let line = |value: u64| {
            u32::try_from(value).map_err(|_| AdvisoryError::Invalid("affected code line too large"))
        };
        let mut evidence: Vec<CorpusEvidenceRef> = Vec::new();
        let mut cite = |citation: &AdvisoryCitation, kind| {
            let item = citation.evidence(kind);
            let known = evidence.iter().any(|e| {
                (&e.corpus, &e.record_id, e.kind, &e.pin_sha)
                    == (&item.corpus, &item.record_id, item.kind, &item.pin_sha)
            });
            if !known {
                evidence.push(item);
            }
        };
        cite(&code.citation, EvidenceKind::Advisory);
        for version in context
            .affected_versions
            .iter()
            .chain(&context.patched_versions)
        {
            cite(&version.citation, EvidenceKind::Advisory);
        }
        if let Some(fix) = &context.fix_commit {
            cite(&fix.citation, EvidenceKind::FixCommit);
        }
        for bug in &context.similar_past_bugs {
            cite(&bug.citation, EvidenceKind::Pattern);
        }
        findings.push(CyberFinding {
            id: format!("{}:{}", context.advisory_id, index + 1),
            scenario: CyberScenario::Advisory,
            title: format!(
                "{}: {}",
                context.advisory_id,
                one_line(&context.summary, MAX_TITLE - 64)
            ),
            cwe: context.cwe.clone(),
            location: FindingLocation::SourceSpan {
                file: code.file.clone(),
                line_start: line(code.line_start)?,
                line_end: line(code.line_end)?,
                sink: code.symbol.clone(),
                taint_source: None,
            },
            severity,
            cvss_vector: vector.clone(),
            cvss_score: score,
            evidence,
            status: FindingStatus::Candidate,
            confidence: None,
            abstain: false,
            rationale: rationale.clone(),
        });
    }
    Ok(findings)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CyberAdvisory {
    pub report_version: String,
    pub advisory_id: String,
    pub summary: String,
    pub impact: String,
    pub affected_versions: Vec<String>,
    pub patches: Vec<String>,
    pub workarounds: Vec<String>,
    /// Computed from the cited record's CVSS vector; `None` when it records none.
    pub cvss: Option<CvssEvaluation>,
    /// EPSS with corpus provenance, or an explicit absence.
    pub epss: ThreatIntelField<EpssData>,
    /// CISA KEV with corpus provenance, or an explicit absence.
    pub kev: ThreatIntelField<KevData>,
    pub citations: Vec<AdvisoryCitation>,
    /// The advisory's findings, sealed by the shared finding report.
    pub finding_report: CyberFindingReport,
    pub rendered_markdown: String,
    /// Covers the prose and scores above together with the sealed findings.
    pub report_sha256: String,
}

#[derive(Serialize)]
struct ReportPayload<'a> {
    report_version: &'a str,
    advisory_id: &'a str,
    summary: &'a str,
    impact: &'a str,
    affected_versions: &'a [String],
    patches: &'a [String],
    workarounds: &'a [String],
    cvss: &'a Option<CvssEvaluation>,
    epss: &'a ThreatIntelField<EpssData>,
    kev: &'a ThreatIntelField<KevData>,
    citations: &'a [AdvisoryCitation],
    finding_report: &'a CyberFindingReport,
    rendered_markdown: &'a str,
}

impl CyberAdvisory {
    /// Draft an advisory from a resolved context. The CVSS score is computed
    /// from the context's vector; EPSS and KEV must be supplied as present data
    /// with corpus provenance for one of the advisory's CVE ids, or as an
    /// explicit absence. Neither is ever defaulted.
    pub fn draft(
        context: &CveContext,
        epss: ThreatIntelField<EpssData>,
        kev: ThreatIntelField<KevData>,
    ) -> Result<Self, AdvisoryError> {
        context.validate()?;
        let cve_ids: Vec<&str> = context.cve_ids().collect();
        validate_threat_intel(&cve_ids, &epss, &kev)?;
        let cvss = context
            .cvss_vector
            .as_deref()
            .map(CvssEvaluation::parse)
            .transpose()?;
        let primary = context
            .citations
            .first()
            .ok_or(AdvisoryError::Invalid("context has no primary citation"))?
            .reference();
        let affected_versions: Vec<_> = context
            .affected_versions
            .iter()
            .map(|v| v.value.clone())
            .collect();
        let patches: Vec<_> = context
            .patched_versions
            .iter()
            .map(|v| format!("Patched in version {}", v.value))
            .collect::<Vec<_>>()
            .into_iter()
            .chain(
                context
                    .fix_commit
                    .iter()
                    .map(|fix| format!("Fix commit {}", fix.commit)),
            )
            .collect();
        let workarounds = if context.workarounds.is_empty() {
            vec!["No workaround is recorded in the cited corpus".into()]
        } else {
            context.workarounds.clone()
        };
        let finding_report = CyberFindingReport::finalize(
            format!("advisory:{}", context.advisory_id),
            advisory_findings(context, cvss.as_ref())?,
        )?;
        let mut advisory = Self {
            report_version: VERSION.into(),
            advisory_id: context.advisory_id.clone(),
            summary: context.summary.clone(),
            impact: context.impact.clone(),
            affected_versions: affected_versions.clone(),
            patches: patches.clone(),
            workarounds: workarounds.clone(),
            cvss,
            epss,
            kev,
            citations: context.citations.clone(),
            finding_report,
            rendered_markdown: String::new(),
            report_sha256: String::new(),
        };
        let mut sections = vec![
            format!("# Security advisory {} {}", context.advisory_id, primary),
            format!("\n## Summary\n{} {}", context.summary, primary),
            format!("\n## Impact\n{} {}", context.impact, primary),
        ];
        let affected = if affected_versions.is_empty() {
            format!("No affected versions are listed. {primary}")
        } else {
            affected_versions
                .iter()
                .zip(&context.affected_versions)
                .map(|(version, evidence)| format!("- {version} {}", evidence.citation.reference()))
                .collect::<Vec<_>>()
                .join("\n")
        };
        sections.push(format!("\n## Affected versions\n{affected}"));
        let patch_text = if patches.is_empty() {
            format!("No patch is listed in the cited corpus. {primary}")
        } else {
            patches
                .iter()
                .enumerate()
                .map(|(index, patch)| {
                    let reference = if patch.starts_with("Fix commit") {
                        context
                            .fix_commit
                            .as_ref()
                            .map(|f| f.citation.reference())
                            .unwrap_or_else(|| primary.clone())
                    } else {
                        context
                            .patched_versions
                            .get(index)
                            .map(|v| v.citation.reference())
                            .unwrap_or_else(|| primary.clone())
                    };
                    format!("- {patch} {reference}")
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        sections.push(format!("\n## Patches\n{patch_text}"));
        sections.push(format!(
            "\n## Workarounds\n{}",
            workarounds
                .iter()
                .map(|workaround| format!("- {workaround} {primary}"))
                .collect::<Vec<_>>()
                .join("\n")
        ));
        sections.push(format!(
            "\n## Score summary\n{}",
            score_lines(
                advisory.cvss.as_ref(),
                &advisory.epss,
                &advisory.kev,
                &primary
            )
            .join("\n")
        ));
        sections.push(format!(
            "\n## Citations\n{}",
            context
                .citations
                .iter()
                .map(|citation| format!("- {}", citation.reference()))
                .collect::<Vec<_>>()
                .join("\n")
        ));
        advisory.rendered_markdown = sections.join("\n");
        verify_advisory_prose(&advisory)?;
        advisory.report_sha256 = advisory.digest()?;
        advisory.to_jcs()?;
        Ok(advisory)
    }

    fn digest(&self) -> Result<String, AdvisoryError> {
        Ok(sha256(&canonical(&ReportPayload {
            report_version: &self.report_version,
            advisory_id: &self.advisory_id,
            summary: &self.summary,
            impact: &self.impact,
            affected_versions: &self.affected_versions,
            patches: &self.patches,
            workarounds: &self.workarounds,
            cvss: &self.cvss,
            epss: &self.epss,
            kev: &self.kev,
            citations: &self.citations,
            finding_report: &self.finding_report,
            rendered_markdown: &self.rendered_markdown,
        })?))
    }

    fn validate(&self) -> Result<(), AdvisoryError> {
        require(
            self.report_version == VERSION
                && identifier(&self.advisory_id)
                && !self.summary.trim().is_empty()
                && !self.impact.trim().is_empty()
                && !self.citations.is_empty(),
            "advisory report metadata",
        )?;
        for citation in &self.citations {
            citation.validate()?;
        }
        // The score is recomputed from the vector, never trusted as stored.
        if let Some(stored) = &self.cvss {
            if CvssEvaluation::parse(stored.vector())? != *stored {
                return Err(ScoreError::InvalidCvssVector(
                    "stored CVSS scores do not match deterministic recalculation".into(),
                )
                .into());
            }
        }
        for reason in [threat_reason(&self.epss), threat_reason(&self.kev)]
            .into_iter()
            .flatten()
        {
            validate_absent_reason(reason)?;
        }
        if let ThreatIntelField::Present(data) = &self.epss {
            data.validate()?;
        }
        if let ThreatIntelField::Present(data) = &self.kev {
            data.validate()?;
        }
        self.check_findings()?;
        verify_advisory_prose(self)?;
        Ok(())
    }

    fn check_findings(&self) -> Result<(), AdvisoryError> {
        self.finding_report.to_jcs()?;
        let (severity, score) = match &self.cvss {
            Some(cvss) => (
                FindingSeverity::from_score(cvss.effective_score()),
                Some(cvss.effective_score()),
            ),
            None => (FindingSeverity::Info, None),
        };
        let cited = |e: &CorpusEvidenceRef| {
            self.citations.iter().any(|c| {
                c.corpus == e.corpus && c.record_id == e.record_id && c.pin_sha == e.pin_sha
            })
        };
        require(
            self.finding_report.session_id == format!("advisory:{}", self.advisory_id)
                && self.finding_report.scope.is_none()
                && self.finding_report.findings.iter().all(|f| {
                    f.scenario == CyberScenario::Advisory
                        && f.severity == severity
                        && f.cvss_score == score
                        && f.evidence.iter().all(cited)
                }),
            "advisory findings diverge from the advisory scores or citations",
        )
    }

    pub fn to_jcs(&self) -> Result<Vec<u8>, AdvisoryError> {
        self.validate()?;
        if self.report_sha256 != self.digest()? {
            return Err(AdvisoryError::Invalid("report digest mismatch"));
        }
        let bytes = canonical(self)?;
        require(bytes.len() <= MAX_REPORT_BYTES, "report byte limit")?;
        Ok(bytes)
    }

    pub fn verify_json(json: &[u8]) -> Result<Self, AdvisoryError> {
        require(json.len() <= MAX_REPORT_BYTES, "report byte limit")?;
        let advisory: Self = serde_json::from_slice(json)?;
        advisory.to_jcs()?;
        Ok(advisory)
    }
}

fn threat_reason<T>(field: &ThreatIntelField<T>) -> Option<&str> {
    match field {
        ThreatIntelField::Absent { reason } => Some(reason),
        ThreatIntelField::Present(_) => None,
    }
}

fn references_in(line: &str) -> Vec<&str> {
    let mut refs = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('[') {
        rest = &rest[start + 1..];
        if let Some(end) = rest.find(']') {
            refs.push(&rest[..end]);
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    refs
}

fn is_fact_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed != "---"
}

pub fn verify_advisory_prose(advisory: &CyberAdvisory) -> Result<(), AdvisoryError> {
    let lowered = advisory.rendered_markdown.to_ascii_lowercase();
    if BANNED_PHRASES.iter().any(|phrase| lowered.contains(phrase)) {
        return Err(citation_failure("banned filler or placeholder phrase"));
    }
    let allowed: Vec<_> = advisory
        .citations
        .iter()
        .map(AdvisoryCitation::reference)
        .chain(threat_references(advisory))
        .collect();
    let mut section: Option<&str> = None;
    for line in advisory.rendered_markdown.lines() {
        let trimmed = line.trim();
        if let Some(heading) = trimmed.strip_prefix("## ") {
            section = Some(heading);
            continue;
        }
        if !is_fact_line(trimmed) || trimmed.starts_with("# Security advisory") {
            continue;
        }
        let refs = references_in(trimmed);
        if refs.is_empty() {
            return Err(citation_failure("factual claim lacks citation"));
        }
        if refs.iter().any(|reference| {
            !allowed
                .iter()
                .any(|known| known == &format!("[{reference}]"))
        }) {
            return Err(citation_failure("citation not present in verified context"));
        }
        if matches!(
            section,
            Some(
                "Summary"
                    | "Impact"
                    | "Affected versions"
                    | "Patches"
                    | "Workarounds"
                    | "Score summary"
            )
        ) {
            // Requiring a valid citation on every factual claim line makes version and hash claims fail closed.
            if trimmed.contains("0x") && refs.is_empty() {
                return Err(citation_failure("uncited commit hash"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTOR: &str = "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H";
    const PIN: &str = "0123456789abcdef0123456789abcdef01234567";
    const EPSS_PIN: &str = "fedcba9876543210fedcba9876543210fedcba98";

    fn citation(corpus: &str, id: &str) -> AdvisoryCitation {
        let summary = format!("{id} evidence");
        let bytes = format!("{summary}\n").into_bytes();
        AdvisoryCitation {
            corpus: corpus.into(),
            record_id: id.into(),
            pin_sha: PIN.into(),
            fetched_at: "2026-11-10T00:00:00Z".into(),
            pinned_citation: PinnedCitation::from_bytes(
                corpus.into(),
                "security/corpus".into(),
                PIN.into(),
                "record.txt".into(),
                &bytes,
                0..summary.len(),
            )
            .unwrap(),
        }
    }

    fn record() -> AdvisoryCorpusRecord {
        let primary = citation("rustsec", "RUSTSEC-2026-0001");
        AdvisoryCorpusRecord {
            advisory_id: "CVE-2026-1234".into(),
            aliases: vec!["GHSA-abcd-ef12-3456".into()],
            corpus: "rustsec".into(),
            record_id: "RUSTSEC-2026-0001".into(),
            summary: "A parser accepts a length beyond its allocation".into(),
            impact: "A remote caller can trigger memory corruption".into(),
            cwe: Some("CWE-119".into()),
            cvss_vector: Some(VECTOR.into()),
            affected_versions: vec!["1.0.0 - 1.4.2".into()],
            patched_versions: vec![">=1.4.3".into()],
            affected_code: vec![AffectedCode {
                file: "src/parser.rs".into(),
                line_start: 42,
                line_end: 48,
                symbol: Some("parse".into()),
                citation: primary.clone(),
            }],
            fix_commit: Some("abcdef0123456789abcdef0123456789abcdef01".into()),
            similar_past_bugs: vec![SimilarPastBug {
                advisory_id: "CVE-2025-9999".into(),
                summary: "A related unchecked parser length".into(),
                cwe: Some("CWE-119".into()),
                citation: primary.clone(),
            }],
            workarounds: vec!["Reject packets larger than the documented maximum".into()],
            citation: primary,
        }
    }

    fn epss(cve_id: &str) -> ThreatIntelField<EpssData> {
        ThreatIntelField::Present(EpssData {
            cve_id: cve_id.into(),
            score: 0.42,
            percentile: 0.91,
            source_corpus: "epss-daily".into(),
            pin_sha: EPSS_PIN.into(),
            fetched_at: "2026-11-10".into(),
            pinned_citation: None,
        })
    }

    fn kev(cve_id: &str, in_kev: bool) -> ThreatIntelField<KevData> {
        ThreatIntelField::Present(KevData {
            cve_id: cve_id.into(),
            in_kev,
            date_added: in_kev.then(|| "2026-11-01".into()),
            due_date: in_kev.then(|| "2026-11-22".into()),
            known_ransomware_campaign_use: None,
            source_corpus: "cisa-kev".into(),
            pin_sha: EPSS_PIN.into(),
            fetched_at: "2026-11-10T00:00:00Z".into(),
            pinned_citation: None,
        })
    }

    fn absent<T>(reason: &str) -> ThreatIntelField<T> {
        ThreatIntelField::absent(reason)
    }

    #[test]
    fn resolves_cve_and_ghsa_from_pinned_corpus_only() {
        let record = record();
        let cve = CveContext::resolve("CVE-2026-1234", std::slice::from_ref(&record)).unwrap();
        let ghsa = CveContext::resolve("GHSA-ABCD-EF12-3456", &[record]).unwrap();
        assert_eq!(cve.advisory_id, ghsa.advisory_id);
        assert_eq!(
            cve.affected_code[0].location(),
            "src/parser.rs:42-48 (parse)"
        );
        assert_eq!(cve.fix_commit.as_ref().unwrap().commit.len(), 40);
        assert_eq!(cve.similar_past_bugs.len(), 1);
    }

    #[test]
    fn malformed_and_missing_identifiers_are_loud_errors() {
        assert!(matches!(
            CveContext::resolve("CVE-26-1", &[record()]),
            Err(AdvisoryError::UnknownAdvisoryId(_))
        ));
        assert!(matches!(
            CveContext::resolve("CVE-2026-9999", &[record()]),
            Err(AdvisoryError::UnknownAdvisoryId(_))
        ));
    }

    #[test]
    fn score_is_computed_from_the_vector_and_threat_intel_carries_provenance() {
        let context = CveContext::resolve("CVE-2026-1234", &[record()]).unwrap();
        let advisory =
            CyberAdvisory::draft(&context, epss("CVE-2026-1234"), kev("CVE-2026-1234", true))
                .unwrap();
        let CvssEvaluation::V31(scores) = advisory.cvss.as_ref().unwrap() else {
            panic!("expected a CVSS 3.1 evaluation");
        };
        assert_eq!(scores.vector, VECTOR);
        assert_eq!(scores.base_score, 9.8);
        let text = &advisory.rendered_markdown;
        assert!(text.contains("scores 9.8 (critical), computed from that vector."));
        assert!(text.contains("EPSS 0.4200 (percentile 0.9100) for CVE-2026-1234 from corpus epss-daily pinned at fedcba98 and fetched 2026-11-10."));
        assert!(text.contains("[epss-daily:CVE-2026-1234@fedcba98]"));
        assert!(text.contains("KEV lists CVE-2026-1234 (added 2026-11-01, due 2026-11-22)"));
        assert!(text.contains("[cisa-kev:CVE-2026-1234@fedcba98]"));
        assert!(text.contains("[rustsec:RUSTSEC-2026-0001@01234567]"));
        let json = advisory.to_jcs().unwrap();
        assert_eq!(
            CyberAdvisory::verify_json(&json).unwrap().to_jcs().unwrap(),
            json
        );

        // A stored score that disagrees with the vector is refused even when
        // the digest is recomputed to match.
        let mut forged = advisory.clone();
        if let Some(CvssEvaluation::V31(scores)) = forged.cvss.as_mut() {
            scores.base_score = 2.0;
        }
        forged.report_sha256 = forged.digest().unwrap();
        assert!(matches!(
            forged.to_jcs(),
            Err(AdvisoryError::Score(ScoreError::InvalidCvssVector(_)))
        ));
    }

    #[test]
    fn missing_epss_kev_and_cvss_are_stated_as_absent_not_guessed() {
        let mut without_vector = record();
        without_vector.cvss_vector = None;
        let context = CveContext::resolve("CVE-2026-1234", &[without_vector]).unwrap();
        let advisory = CyberAdvisory::draft(
            &context,
            absent("no EPSS corpus is pinned for this run"),
            absent("no KEV corpus is pinned for this run"),
        )
        .unwrap();
        assert!(advisory.cvss.is_none());
        let text = &advisory.rendered_markdown;
        assert!(text.contains("No CVSS vector is recorded in the cited record"));
        assert!(text.contains("EPSS is absent: no EPSS corpus is pinned for this run."));
        assert!(text.contains("KEV is absent: no KEV corpus is pinned for this run."));
        let json: serde_json::Value = serde_json::from_slice(&advisory.to_jcs().unwrap()).unwrap();
        assert_eq!(json["epss"]["status"], "absent");
        assert_eq!(json["kev"]["status"], "absent");
        assert!(json["cvss"].is_null());
        let finding = &advisory.finding_report.findings[0];
        assert_eq!(finding.severity, FindingSeverity::Info);
        assert!(finding.cvss_score.is_none() && finding.cvss_vector.is_none());
        assert!(finding.rationale.contains("Severity is not assessed"));
    }

    #[test]
    fn bare_or_mismatched_scores_are_refused() {
        let context = CveContext::resolve("CVE-2026-1234", &[record()]).unwrap();
        assert!(matches!(
            CyberAdvisory::draft(&context, epss("CVE-2020-0001"), absent("none")),
            Err(AdvisoryError::Invalid(_))
        ));
        let ThreatIntelField::Present(mut data) = epss("CVE-2026-1234") else {
            unreachable!()
        };
        data.pin_sha = "main".into();
        assert!(matches!(
            CyberAdvisory::draft(&context, ThreatIntelField::Present(data), absent("none")),
            Err(AdvisoryError::Score(_))
        ));
        assert!(matches!(
            CyberAdvisory::draft(
                &context,
                absent("see [rustsec:RUSTSEC-2026-0001@01234567]"),
                absent("none")
            ),
            Err(AdvisoryError::Invalid(_))
        ));
        let mut malformed = record();
        malformed.cvss_vector = Some("CVSS:3.1/AV:N/AC:L".into());
        assert!(matches!(
            CveContext::resolve("CVE-2026-1234", &[malformed]),
            Err(AdvisoryError::Score(_))
        ));
        let mut v40 = record();
        v40.cvss_vector =
            Some("CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N".into());
        let context = CveContext::resolve("CVE-2026-1234", &[v40]).unwrap();
        let advisory = CyberAdvisory::draft(&context, absent("none"), absent("none")).unwrap();
        let finding = &advisory.finding_report.findings[0];
        assert_eq!(
            finding.cvss_vector.as_deref(),
            Some("CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N")
        );
        assert_eq!(finding.cvss_score, Some(9.3));
        assert_eq!(finding.severity, FindingSeverity::Critical);
    }

    #[test]
    fn the_finding_carries_the_vector_and_the_effective_score_the_shared_schema_verifies() {
        // A temporal metric lowers the effective score below the base score;
        // the finding, the advisory text and the schema all use the same one.
        let mut temporal = record();
        temporal.cvss_vector = Some(format!("{VECTOR}/E:P/RL:O/RC:C"));
        let context = CveContext::resolve("CVE-2026-1234", &[temporal]).unwrap();
        let advisory = CyberAdvisory::draft(&context, absent("none"), absent("none")).unwrap();
        let effective = advisory.cvss.as_ref().unwrap().effective_score();
        assert!(effective < 9.8);
        let finding = &advisory.finding_report.findings[0];
        assert_eq!(finding.cvss_score, Some(effective));
        assert_eq!(
            finding.cvss_vector.as_deref(),
            Some(format!("{VECTOR}/E:P/RL:O/RC:C").as_str())
        );
        assert_eq!(finding.severity, FindingSeverity::from_score(effective));
        assert!(advisory
            .rendered_markdown
            .contains(&format!("scores {effective:.1}")));
        advisory.to_jcs().unwrap();
    }

    #[test]
    fn findings_are_shared_advisory_findings_with_evidence() {
        let context = CveContext::resolve("CVE-2026-1234", &[record()]).unwrap();
        let advisory = CyberAdvisory::draft(&context, absent("none"), absent("none")).unwrap();
        let report = &advisory.finding_report;
        assert_eq!(report.findings.len(), 1);
        assert!(report.scope.is_none());
        let finding = &report.findings[0];
        assert_eq!(finding.scenario, CyberScenario::Advisory);
        assert_eq!(finding.status, FindingStatus::Candidate);
        assert_eq!(finding.cwe.as_deref(), Some("CWE-119"));
        assert_eq!(finding.severity, FindingSeverity::Critical);
        assert_eq!(finding.cvss_score, Some(9.8));
        assert_eq!(finding.cvss_vector.as_deref(), Some(VECTOR));
        assert!(matches!(
            &finding.location,
            FindingLocation::SourceSpan { file, line_start: 42, line_end: 48, sink: Some(sink), .. }
                if file == "src/parser.rs" && sink == "parse"
        ));
        let kinds: Vec<_> = finding.evidence.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [
                EvidenceKind::Advisory,
                EvidenceKind::FixCommit,
                EvidenceKind::Pattern
            ]
        );
        CyberFindingReport::verify_json(&report.to_jcs().unwrap()).unwrap();

        let mut no_code = record();
        no_code.affected_code.clear();
        let context = CveContext::resolve("CVE-2026-1234", &[no_code]).unwrap();
        let advisory = CyberAdvisory::draft(&context, absent("none"), absent("none")).unwrap();
        assert!(advisory.finding_report.findings.is_empty());

        let mut tampered = advisory;
        tampered.finding_report.session_id = "advisory:other".into();
        assert!(tampered.to_jcs().is_err());
    }

    #[test]
    fn citation_fetch_dates_use_the_shared_schema() {
        let mut stale = record();
        stale.citation.fetched_at = "yesterday".into();
        stale.affected_code[0].citation.fetched_at = "yesterday".into();
        assert!(matches!(
            CveContext::resolve("CVE-2026-1234", &[stale]),
            Err(AdvisoryError::Finding(FindingError::Invalid { .. }))
        ));
    }

    #[test]
    fn uncited_claim_and_slop_fail_closed() {
        let context = CveContext::resolve("CVE-2026-1234", &[record()]).unwrap();
        let mut advisory = CyberAdvisory::draft(&context, absent("none"), absent("none")).unwrap();
        advisory
            .rendered_markdown
            .push_str("\nUncited version 9.9.9 claims certainty");
        assert!(matches!(
            verify_advisory_prose(&advisory),
            Err(AdvisoryError::CitationCheckFailed(_))
        ));
        let mut slop = advisory;
        slop.rendered_markdown
            .push_str("\n- TODO cite this [rustsec:RUSTSEC-2026-0001@01234567]");
        assert!(matches!(
            verify_advisory_prose(&slop),
            Err(AdvisoryError::CitationCheckFailed(_))
        ));
    }
}
