//! Deterministic, evidence-gated source-to-sink code review (`cyber.code_review`,
//! #2771, #2767, #2769).
//!
//! The module makes no network calls and executes no code. Findings, evidence
//! and sealing come from the shared schema in [`crate::cyber_finding`]: each
//! ranked candidate is a [`CyberFinding`] with `scenario: CodeReview` and a
//! `SourceSpan` location, citing [`CorpusEvidenceRef`] values (which enforce
//! `YYYY-MM-DD` or RFC 3339 fetch dates), sealed by
//! [`CyberFindingReport::finalize`]. A candidate that matches no rule, is
//! sanitized, or has no corpus evidence is an abstained finding, never a guess.
//!
//! What stays here is the rules, the ranking and the abstention logic.

use crate::cyber_finding::{
    valid_cwe, CorpusEvidenceRef, CyberFinding, CyberFindingReport, CyberScenario, FindingError,
    FindingLocation, FindingSeverity, FindingStatus,
};
use crate::hub_evidence::jcs_canonicalize;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};

const VERSION: &str = "xerj-cyber-code-review/v1";
const MAX_REPORT_BYTES: usize = 8 * 1024 * 1024;
const MAX_TEXT: usize = 4096;
const MAX_TITLE: usize = 512;
/// Evidence cited per finding, best match first; the shared schema caps it at 256.
const MAX_EVIDENCE_PER_FINDING: usize = 16;

#[derive(Debug, thiserror::Error)]
pub enum CodeReviewError {
    #[error("invalid code review input: {0}")]
    Invalid(&'static str),
    /// Evidence, location and seal refusals come from the shared finding report.
    #[error(transparent)]
    Finding(#[from] FindingError),
    #[error("code review JSON: {0}")]
    Json(#[from] serde_json::Error),
}

type Result<T> = std::result::Result<T, CodeReviewError>;

fn require(ok: bool, reason: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(CodeReviewError::Invalid(reason))
    }
}

fn plain_line(text: &str, max_chars: usize) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= max_chars
        && !text.chars().any(char::is_control)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodeLanguage {
    Rust,
    Python,
    TypeScript,
    JavaScript,
    Go,
    Sql,
}

impl CodeLanguage {
    pub fn from_path(path: &str) -> Option<Self> {
        match path.rsplit('.').next()? {
            "rs" => Some(Self::Rust),
            "py" => Some(Self::Python),
            "ts" | "tsx" => Some(Self::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "go" => Some(Self::Go),
            "sql" => Some(Self::Sql),
            _ => None,
        }
    }
}

/// A source-to-sink rule. `severity` is the impact band of the weakness class
/// the rule looks for; it is a triage hint, not a CVSS rating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSinkRule {
    pub language: CodeLanguage,
    pub name: String,
    pub sources: Vec<String>,
    pub sinks: Vec<String>,
    pub sanitizers: Vec<String>,
    pub cwe: String,
    pub severity: FindingSeverity,
}

impl SourceSinkRule {
    pub fn builtin(language: CodeLanguage) -> Vec<Self> {
        use CodeLanguage::*;
        use FindingSeverity::{High, Medium};

        match language {
            Rust => vec![
                Self::new(
                    language,
                    "rust-command-injection",
                    &["std::env::args", "std::env::var", "request", "user_input"],
                    &["Command::new", "execute", "write_all"],
                    &["shell_escape", "validate", "allowlist"],
                    "CWE-78",
                    High,
                ),
                Self::new(
                    language,
                    "rust-sql-injection",
                    &["std::env::args", "request", "user_input"],
                    &["query", "execute", "sqlx::query"],
                    &["bind", "query!", "quote"],
                    "CWE-89",
                    High,
                ),
                Self::new(
                    language,
                    "rust-path-traversal",
                    &["request", "url", "user_input"],
                    &["File::open", "std::fs::read", "Path::join"],
                    &["canonicalize", "components", "allowlist"],
                    "CWE-22",
                    Medium,
                ),
            ],
            Python => vec![
                Self::new(
                    language,
                    "python-command-injection",
                    &["request.args", "input", "sys.argv", "os.environ"],
                    &["os.system", "subprocess", "Popen"],
                    &["shlex.quote", "allowlist", "validate"],
                    "CWE-78",
                    High,
                ),
                Self::new(
                    language,
                    "python-sql-injection",
                    &["request.args", "input", "sys.argv"],
                    &["execute", "executemany", "raw"],
                    &["parameter", "bind", "escape"],
                    "CWE-89",
                    High,
                ),
                Self::new(
                    language,
                    "python-code-injection",
                    &["request", "input", "sys.argv"],
                    &["eval", "exec"],
                    &["literal_eval", "allowlist", "validate"],
                    "CWE-95",
                    High,
                ),
            ],
            TypeScript | JavaScript => vec![
                Self::new(
                    language,
                    "javascript-sql-injection",
                    &["req.query", "req.body", "req.params", "process.env"],
                    &["query", "execute", "raw"],
                    &["parameter", "placeholder", "escapeId"],
                    "CWE-89",
                    High,
                ),
                Self::new(
                    language,
                    "javascript-command-injection",
                    &["req.query", "req.body", "process.env"],
                    &["exec", "execSync", "spawn"],
                    &["allowlist", "validate", "shellEscape"],
                    "CWE-78",
                    High,
                ),
                Self::new(
                    language,
                    "javascript-dom-xss",
                    &["location", "req.query", "req.body"],
                    &["innerHTML", "document.write", "dangerouslySetInnerHTML"],
                    &["sanitize", "textContent", "escape"],
                    "CWE-79",
                    Medium,
                ),
            ],
            Go => vec![
                Self::new(
                    language,
                    "go-command-injection",
                    &["r.FormValue", "r.URL.Query", "os.Args", "os.Getenv"],
                    &["exec.Command", "exec.CommandContext"],
                    &["allowlist", "validation", "sanitize"],
                    "CWE-78",
                    High,
                ),
                Self::new(
                    language,
                    "go-sql-injection",
                    &["r.FormValue", "r.URL.Query", "os.Args"],
                    &["db.Query", "db.Exec", "QueryRow"],
                    &["$1", "?", "Prepare"],
                    "CWE-89",
                    High,
                ),
                Self::new(
                    language,
                    "go-path-traversal",
                    &["r.FormValue", "r.URL.Query"],
                    &["os.Open", "os.ReadFile", "filepath.Join"],
                    &["filepath.Clean", "filepath.Rel", "allowlist"],
                    "CWE-22",
                    Medium,
                ),
            ],
            Sql => vec![Self::new(
                language,
                "sql-dynamic-injection",
                &["input", "parameter", "request"],
                &["EXECUTE", "sp_executesql", "PREPARE"],
                &["sp_executesql", "QUOTENAME", "bind"],
                "CWE-89",
                High,
            )],
        }
    }

    pub fn built_in(language: CodeLanguage) -> Vec<Self> {
        Self::builtin(language)
    }

    pub fn custom(
        language: CodeLanguage,
        name: impl Into<String>,
        sources: Vec<String>,
        sinks: Vec<String>,
        sanitizers: Vec<String>,
        cwe: impl Into<String>,
        severity: FindingSeverity,
    ) -> Result<Self> {
        let rule = Self {
            language,
            name: name.into(),
            sources,
            sinks,
            sanitizers,
            cwe: cwe.into(),
            severity,
        };
        rule.validate()?;
        Ok(rule)
    }

    fn new(
        language: CodeLanguage,
        name: &str,
        sources: &[&str],
        sinks: &[&str],
        sanitizers: &[&str],
        cwe: &str,
        severity: FindingSeverity,
    ) -> Self {
        Self {
            language,
            name: name.into(),
            sources: sources.iter().map(|s| (*s).into()).collect(),
            sinks: sinks.iter().map(|s| (*s).into()).collect(),
            sanitizers: sanitizers.iter().map(|s| (*s).into()).collect(),
            cwe: cwe.into(),
            severity,
        }
    }

    fn validate(&self) -> Result<()> {
        require(
            plain_line(&self.name, 128)
                && !self.sources.is_empty()
                && !self.sinks.is_empty()
                && valid_cwe(&self.cwe),
            "invalid source/sink rule",
        )
    }

    fn matches(&self, candidate: &TaintCandidate) -> bool {
        self.language == candidate.language
            && self.sinks.iter().any(|sink| {
                candidate.sink == *sink
                    || (candidate.code.contains(sink) && candidate.code.contains(&candidate.sink))
            })
            && self.sources.iter().any(|source| {
                candidate.code.contains(source)
                    || candidate
                        .source_path
                        .as_deref()
                        .is_some_and(|path| path.contains(source))
            })
    }

    fn has_sanitizer(&self, candidate: &TaintCandidate) -> bool {
        self.sanitizers
            .iter()
            .any(|guard| candidate.code.contains(guard))
            || candidate
                .guard
                .as_deref()
                .is_some_and(|guard| self.sanitizers.iter().any(|known| guard.contains(known)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaintCandidate {
    pub file: String,
    pub line_start: u64,
    pub line_end: u64,
    pub language: CodeLanguage,
    pub sink: String,
    pub source_path: Option<String>,
    pub code: String,
    pub guard: Option<String>,
}

impl TaintCandidate {
    pub fn new(
        file: impl Into<String>,
        line_start: u64,
        line_end: u64,
        language: CodeLanguage,
        sink: impl Into<String>,
        source_path: Option<String>,
        code: impl Into<String>,
    ) -> Result<Self> {
        let candidate = Self {
            file: file.into(),
            line_start,
            line_end,
            language,
            sink: sink.into(),
            source_path,
            code: code.into(),
            guard: None,
        };
        candidate.validate()?;
        Ok(candidate)
    }

    fn validate(&self) -> Result<()> {
        require(
            !self.file.trim().is_empty()
                && self.line_start > 0
                && self.line_start <= self.line_end
                && self.line_end <= u64::from(u32::MAX)
                && plain_line(&self.sink, 256)
                && self
                    .source_path
                    .as_deref()
                    .is_none_or(|s| plain_line(s, 256))
                && !self.code.trim().is_empty(),
            "candidate location, sink, and code are required",
        )
    }
}

/// A prior vulnerability the ranking compares candidates with. Provenance is
/// the shared [`CorpusEvidenceRef`]; `cwe` and `summary` drive the ranking.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriorVulnRecord {
    pub evidence: CorpusEvidenceRef,
    pub cwe: String,
    pub summary: String,
}

impl PriorVulnRecord {
    fn validate(&self) -> Result<()> {
        require(
            valid_cwe(&self.cwe)
                && !self.summary.trim().is_empty()
                && self.summary.chars().count() <= MAX_TEXT
                && !self.summary.chars().any(char::is_control)
                && self.evidence.pinned_citation.is_some(),
            "invalid prior vulnerability record",
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbstentionReason {
    NoMatchingRule,
    Sanitized,
    NoCorpusEvidence,
}

impl AbstentionReason {
    fn rationale(self) -> &'static str {
        match self {
            Self::NoMatchingRule => {
                "abstained: no built-in or custom source/sink rule matched this candidate"
            }
            Self::Sanitized => {
                "abstained: a sanitizer or guard is present for every matching rule"
            }
            Self::NoCorpusEvidence => {
                "abstained: no cited prior vulnerability matched the rule's CWE and lexical evidence"
            }
        }
    }
}

/// Why the abstained [`CyberFinding`] named by `finding_id` abstained.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeReviewAbstention {
    pub finding_id: String,
    pub reason: AbstentionReason,
}

/// Ranking score of the ranked [`CyberFinding`] named by `finding_id`: exact
/// CWE plus the matched rule is the structural signal, token Dice similarity
/// the lexical tie breaker. It is not a calibrated probability.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingSimilarity {
    pub finding_id: String,
    pub similarity: f64,
}

fn tokens(input: &str) -> BTreeSet<String> {
    input
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|part| part.len() >= 3)
        .map(|part| part.to_ascii_lowercase())
        .collect()
}

fn similarity(candidate: &TaintCandidate, rule: &SourceSinkRule, record: &PriorVulnRecord) -> f64 {
    if record.cwe != rule.cwe {
        return 0.0;
    }
    let lhs = tokens(&format!(
        "{} {} {} {}",
        candidate.sink,
        candidate.code,
        rule.name,
        candidate.source_path.as_deref().unwrap_or("")
    ));
    let rhs = tokens(&record.summary);
    let common = lhs.intersection(&rhs).count() as f64;
    if common == 0.0 {
        return 0.0;
    }
    let union = (lhs.len().max(1) + rhs.len().max(1) - common as usize) as f64;
    // Exact CWE plus the matched rule is the structural signal; token Dice is the lexical tie breaker.
    (0.75 + 0.25 * (2.0 * common / union)).min(1.0)
}

fn source_span(candidate: &TaintCandidate) -> FindingLocation {
    FindingLocation::SourceSpan {
        file: candidate.file.clone(),
        line_start: u32::try_from(candidate.line_start).unwrap_or(u32::MAX),
        line_end: u32::try_from(candidate.line_end).unwrap_or(u32::MAX),
        sink: Some(candidate.sink.clone()),
        taint_source: candidate.source_path.clone(),
    }
}

fn truncate(text: String, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn abstained_finding(
    id: &str,
    candidate: &TaintCandidate,
    reason: AbstentionReason,
) -> CyberFinding {
    CyberFinding {
        id: id.to_string(),
        scenario: CyberScenario::CodeReview,
        title: truncate(
            format!(
                "Abstained: {} at {}:{}",
                candidate.sink, candidate.file, candidate.line_start
            ),
            MAX_TITLE,
        ),
        cwe: None,
        location: source_span(candidate),
        severity: FindingSeverity::Info,
        cvss_vector: None,
        cvss_score: None,
        evidence: Vec::new(),
        status: FindingStatus::Abstained,
        confidence: None,
        abstain: true,
        rationale: reason.rationale().into(),
    }
}

fn ranked_rationale(rule: &SourceSinkRule, candidate: &TaintCandidate, score: f64) -> String {
    format!(
        "Rule `{}` ({}) matched sink `{}` and no sanitizer or guard was found; lexical similarity {score:.2} to the cited prior vulnerabilities. A match is a candidate to review, not a confirmed vulnerability; no code was executed.",
        rule.name, rule.cwe, candidate.sink
    )
}

/// Source-review result: a sealed shared report plus the ranking and abstention
/// detail specific to this scenario. The shared report holds the only digest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeReviewReport {
    pub report_version: String,
    pub repository: String,
    pub finding_report: CyberFindingReport,
    pub ranking: Vec<FindingSimilarity>,
    pub abstentions: Vec<CodeReviewAbstention>,
}

impl CodeReviewReport {
    pub fn evaluate(
        repository: impl Into<String>,
        candidates: &[TaintCandidate],
        records: &[PriorVulnRecord],
        custom_rules: &[SourceSinkRule],
    ) -> Result<Self> {
        let repository = repository.into();
        require(plain_line(&repository, 256), "repository required")?;
        for candidate in candidates {
            candidate.validate()?;
        }
        for record in records {
            record.validate()?;
        }
        for rule in custom_rules {
            rule.validate()?;
        }
        let mut rules: Vec<_> = [
            CodeLanguage::Rust,
            CodeLanguage::Python,
            CodeLanguage::TypeScript,
            CodeLanguage::JavaScript,
            CodeLanguage::Go,
            CodeLanguage::Sql,
        ]
        .into_iter()
        .flat_map(SourceSinkRule::builtin)
        .collect();
        rules.extend_from_slice(custom_rules);

        let mut ranked: Vec<(f64, CyberFinding)> = Vec::new();
        let mut abstained = Vec::new();
        let mut abstentions = Vec::new();
        for (index, candidate) in candidates.iter().enumerate() {
            let id = format!("cr-{}", index + 1);
            let mut abstain = |reason| {
                abstained.push(abstained_finding(&id, candidate, reason));
                abstentions.push(CodeReviewAbstention {
                    finding_id: id.clone(),
                    reason,
                });
            };
            let matching_rules: Vec<_> = rules
                .iter()
                .filter(|rule| rule.matches(candidate))
                .collect();
            if matching_rules.is_empty() {
                abstain(AbstentionReason::NoMatchingRule);
                continue;
            }
            let active_rules: Vec<_> = matching_rules
                .iter()
                .filter(|rule| !rule.has_sanitizer(candidate))
                .copied()
                .collect();
            if active_rules.is_empty() {
                abstain(AbstentionReason::Sanitized);
                continue;
            }
            let mut matches: Vec<_> = active_rules
                .iter()
                .flat_map(|rule| {
                    records.iter().filter_map(move |record| {
                        let score = similarity(candidate, rule, record);
                        (score > 0.0).then_some((score, record, *rule))
                    })
                })
                .collect();
            matches.sort_by(|a, b| {
                b.0.total_cmp(&a.0)
                    .then_with(|| a.2.cwe.cmp(&b.2.cwe))
                    .then_with(|| a.1.evidence.corpus.cmp(&b.1.evidence.corpus))
                    .then_with(|| a.1.evidence.record_id.cmp(&b.1.evidence.record_id))
                    .then_with(|| a.1.evidence.pin_sha.cmp(&b.1.evidence.pin_sha))
            });
            let Some(&(score, _, rule)) = matches.first() else {
                abstain(AbstentionReason::NoCorpusEvidence);
                continue;
            };
            let mut seen = HashSet::new();
            let evidence: Vec<CorpusEvidenceRef> = matches
                .iter()
                .filter(|(_, _, matched)| matched.cwe == rule.cwe)
                .map(|(_, record, _)| &record.evidence)
                .filter(|e| seen.insert((&e.corpus, &e.record_id, e.kind, &e.pin_sha)))
                .take(MAX_EVIDENCE_PER_FINDING)
                .cloned()
                .collect();
            ranked.push((
                score,
                CyberFinding {
                    id: id.clone(),
                    scenario: CyberScenario::CodeReview,
                    title: truncate(
                        format!(
                            "{}: {} at {}:{}",
                            rule.name, candidate.sink, candidate.file, candidate.line_start
                        ),
                        MAX_TITLE,
                    ),
                    cwe: Some(rule.cwe.clone()),
                    location: source_span(candidate),
                    severity: rule.severity,
                    cvss_vector: None,
                    cvss_score: None,
                    evidence,
                    status: FindingStatus::Candidate,
                    confidence: None,
                    abstain: false,
                    rationale: ranked_rationale(rule, candidate, score),
                },
            ));
        }

        let order = |f: &CyberFinding| match &f.location {
            FindingLocation::SourceSpan {
                file,
                line_start,
                sink,
                ..
            } => (file.clone(), *line_start, sink.clone()),
            FindingLocation::Endpoint { .. } => (String::new(), 0, None),
        };
        ranked.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| order(&a.1).cmp(&order(&b.1)))
        });
        let ranking = ranked
            .iter()
            .map(|(similarity, finding)| FindingSimilarity {
                finding_id: finding.id.clone(),
                similarity: *similarity,
            })
            .collect();
        let findings: Vec<_> = ranked
            .into_iter()
            .map(|(_, finding)| finding)
            .chain(abstained)
            .collect();
        let report = Self {
            report_version: VERSION.into(),
            finding_report: CyberFindingReport::finalize(repository.clone(), findings)?,
            repository,
            ranking,
            abstentions,
        };
        report.to_jcs()?;
        Ok(report)
    }

    /// The findings that are not abstentions, best match first.
    pub fn reported_findings(&self) -> impl Iterator<Item = &CyberFinding> {
        self.finding_report.findings.iter().filter(|f| !f.abstain)
    }

    /// Re-check the shared report (digest, evidence) and that the ranking and
    /// abstention detail still describes exactly the sealed findings.
    pub fn verify(&self) -> Result<()> {
        require(
            self.report_version == VERSION
                && self.repository == self.finding_report.session_id
                && self.finding_report.scope.is_none(),
            "report metadata",
        )?;
        self.finding_report.to_jcs()?;
        let mismatch = "ranking or abstentions diverge from the sealed findings";
        let findings = &self.finding_report.findings;
        let split = findings.iter().take_while(|f| !f.abstain).count();
        let (ranked, abstained) = findings.split_at(split);
        require(
            ranked.len() == self.ranking.len() && abstained.len() == self.abstentions.len(),
            mismatch,
        )?;
        let mut previous = f64::INFINITY;
        for (finding, rank) in ranked.iter().zip(&self.ranking) {
            require(
                finding.id == rank.finding_id
                    && finding.scenario == CyberScenario::CodeReview
                    && finding.status == FindingStatus::Candidate
                    && matches!(finding.location, FindingLocation::SourceSpan { .. })
                    && rank.similarity.is_finite()
                    && (0.0..=1.0).contains(&rank.similarity)
                    && rank.similarity <= previous
                    && finding
                        .rationale
                        .contains(&format!("similarity {:.2}", rank.similarity)),
                mismatch,
            )?;
            previous = rank.similarity;
        }
        for (finding, abstention) in abstained.iter().zip(&self.abstentions) {
            require(
                finding.id == abstention.finding_id
                    && finding.scenario == CyberScenario::CodeReview
                    && finding.rationale == abstention.reason.rationale(),
                mismatch,
            )?;
        }
        Ok(())
    }

    pub fn to_jcs(&self) -> Result<Vec<u8>> {
        self.verify()?;
        let bytes = jcs_canonicalize(self)
            .map_err(|_| CodeReviewError::Invalid("report canonicalization failed"))?;
        require(bytes.len() <= MAX_REPORT_BYTES, "report byte limit")?;
        Ok(bytes)
    }

    pub fn verify_json(json: &[u8]) -> Result<Self> {
        require(json.len() <= MAX_REPORT_BYTES, "report byte limit")?;
        let report: Self = serde_json::from_slice(json)?;
        report.to_jcs()?;
        Ok(report)
    }
}

/// Precision, recall and F1 of one [`evaluate_seeded_benchmark`] run over a
/// caller-supplied fixture.
///
/// This is a unit-fixture check of the ranking and abstention logic, not a
/// benchmark: a score of 1.0 on a handful of hand-built cases says nothing about
/// precision or recall on real code.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeededBenchmarkResult {
    pub precision: f64,
    pub recall: f64,
    pub f1: f64,
    pub true_positives: u64,
    pub false_positives: u64,
    pub false_negatives: u64,
}

/// Score [`CodeReviewReport::evaluate`] against hand-labelled fixture cases.
///
/// The module's own unit test runs this on four hand-built candidates (two
/// vulnerable, one sanitized, one with no corpus evidence), where perfect
/// scores confirm the plumbing and nothing more. It is a unit fixture, not a
/// benchmark result, and must not be quoted as one.
pub fn evaluate_seeded_benchmark(
    candidates: &[TaintCandidate],
    expected_vulnerable: &[usize],
    records: &[PriorVulnRecord],
    custom_rules: &[SourceSinkRule],
) -> Result<SeededBenchmarkResult> {
    let report = CodeReviewReport::evaluate("seeded-fixture", candidates, records, custom_rules)?;
    let expected: BTreeSet<String> = expected_vulnerable
        .iter()
        .filter_map(|i| candidates.get(*i))
        .map(|c| format!("{}:{}:{}", c.file, c.line_start, c.sink))
        .collect();
    let found: BTreeSet<String> = report
        .reported_findings()
        .filter_map(|f| match &f.location {
            FindingLocation::SourceSpan {
                file,
                line_start,
                sink: Some(sink),
                ..
            } => Some(format!("{file}:{line_start}:{sink}")),
            _ => None,
        })
        .collect();
    let tp = expected.intersection(&found).count() as u64;
    let fp = found.difference(&expected).count() as u64;
    let fn_ = expected.difference(&found).count() as u64;
    let precision = if tp + fp == 0 {
        0.0
    } else {
        tp as f64 / (tp + fp) as f64
    };
    let recall = if tp + fn_ == 0 {
        0.0
    } else {
        tp as f64 / (tp + fn_) as f64
    };
    let f1 = if precision + recall == 0.0 {
        0.0
    } else {
        2.0 * precision * recall / (precision + recall)
    };
    Ok(SeededBenchmarkResult {
        precision,
        recall,
        f1,
        true_positives: tp,
        false_positives: fp,
        false_negatives: fn_,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cyber_finding::EvidenceKind;
    use crate::hub_evidence::PinnedCitation;

    const PIN: &str = "0123456789abcdef0123456789abcdef01234567";

    fn record(corpus: &str, id: &str, cwe: &str, summary: &str) -> PriorVulnRecord {
        let bytes = format!("{summary}\n").into_bytes();
        let pinned = PinnedCitation::from_bytes(
            corpus.into(),
            "fixtures/security-corpus".into(),
            PIN.into(),
            "records.txt".into(),
            &bytes,
            0..summary.len(),
        )
        .unwrap();
        PriorVulnRecord {
            evidence: CorpusEvidenceRef {
                corpus: corpus.into(),
                record_id: id.into(),
                kind: EvidenceKind::Advisory,
                pin_sha: PIN.into(),
                fetched_at: "2026-11-10T00:00:00Z".into(),
                pinned_citation: Some(pinned),
            },
            cwe: cwe.into(),
            summary: summary.into(),
        }
    }

    fn fixtures() -> Vec<TaintCandidate> {
        vec![
            TaintCandidate {
                file: "seed/python.rs".into(),
                line_start: 2,
                line_end: 2,
                language: CodeLanguage::Python,
                sink: "os.system".into(),
                source_path: Some("request.args".into()),
                code: "os.system(request.args['cmd'])".into(),
                guard: None,
            },
            TaintCandidate {
                file: "seed/node.ts".into(),
                line_start: 4,
                line_end: 5,
                language: CodeLanguage::TypeScript,
                sink: "query".into(),
                source_path: Some("req.body".into()),
                code: "db.query(req.body.sql)".into(),
                guard: None,
            },
            TaintCandidate {
                file: "seed/safe.py".into(),
                line_start: 7,
                line_end: 7,
                language: CodeLanguage::Python,
                sink: "os.system".into(),
                source_path: Some("request.args".into()),
                code: "os.system(shlex.quote(request.args['cmd']))".into(),
                guard: Some("shlex.quote".into()),
            },
            TaintCandidate {
                file: "seed/abstain.rs".into(),
                line_start: 9,
                line_end: 9,
                language: CodeLanguage::Rust,
                sink: "File::open".into(),
                source_path: Some("request".into()),
                code: "File::open(request.path)".into(),
                guard: None,
            },
        ]
    }

    fn fixture_records() -> Vec<PriorVulnRecord> {
        vec![
            record(
                "rust-vulns",
                "CMD-1",
                "CWE-78",
                "request argument reaches os.system command sink",
            ),
            record(
                "cve",
                "SQL-1",
                "CWE-89",
                "untrusted request body reaches database query sink",
            ),
        ]
    }

    #[test]
    fn seeded_fixture_scores_four_hand_built_cases_and_is_not_a_benchmark() {
        let candidates = fixtures();
        assert_eq!(candidates.len(), 4);
        let result =
            evaluate_seeded_benchmark(&candidates, &[0, 1], &fixture_records(), &[]).unwrap();
        assert_eq!(result.precision, 1.0);
        assert_eq!(result.recall, 1.0);
        assert_eq!(result.f1, 1.0);
        assert_eq!(result.false_positives, 0);
        assert_eq!(result.true_positives, 2);
    }

    #[test]
    fn findings_are_shared_cyber_findings_with_source_span_and_evidence() {
        let report =
            CodeReviewReport::evaluate("fixture", &fixtures(), &fixture_records(), &[]).unwrap();
        assert!(report.finding_report.scope.is_none());
        let reported: Vec<_> = report.reported_findings().collect();
        assert_eq!(reported.len(), 2);
        for finding in &reported {
            assert_eq!(finding.scenario, CyberScenario::CodeReview);
            assert_eq!(finding.status, FindingStatus::Candidate);
            assert_eq!(finding.severity, FindingSeverity::High);
            assert!(finding.cvss_vector.is_none() && finding.cvss_score.is_none());
            assert_eq!(finding.evidence.len(), 1);
            assert!(finding.evidence[0].pinned_citation.is_some());
        }
        let command = reported
            .iter()
            .find(|f| f.cwe.as_deref() == Some("CWE-78"))
            .unwrap();
        assert!(matches!(
            &command.location,
            FindingLocation::SourceSpan { file, line_start: 2, line_end: 2, sink: Some(sink), taint_source: Some(source) }
                if file == "seed/python.rs" && sink == "os.system" && source == "request.args"
        ));
        assert_eq!(report.abstentions.len(), 2);
        assert_eq!(report.abstentions[0].reason, AbstentionReason::Sanitized);
        assert_eq!(
            report.abstentions[1].reason,
            AbstentionReason::NoCorpusEvidence
        );
        assert!(report.finding_report.findings.iter().any(|f| f.abstain));
        CyberFindingReport::verify_json(&report.finding_report.to_jcs().unwrap()).unwrap();
    }

    #[test]
    fn evidence_dates_are_validated_by_the_shared_schema() {
        let mut stale = fixture_records();
        stale[0].evidence.fetched_at = "yesterday".into();
        assert!(matches!(
            CodeReviewReport::evaluate("fixture", &fixtures()[..1], &stale, &[]),
            Err(CodeReviewError::Finding(FindingError::Invalid { .. }))
        ));
        let mut dated = fixture_records();
        dated[0].evidence.fetched_at = "2026-11-10".into();
        CodeReviewReport::evaluate("fixture", &fixtures()[..1], &dated, &[]).unwrap();
        let mut unpinned = fixture_records();
        unpinned[0].evidence.pinned_citation = None;
        assert!(matches!(
            CodeReviewReport::evaluate("fixture", &fixtures()[..1], &unpinned, &[]),
            Err(CodeReviewError::Invalid(_))
        ));
    }

    #[test]
    fn no_evidence_becomes_explicit_abstention() {
        let candidates = fixtures();
        let report = CodeReviewReport::evaluate("fixture", &candidates[..1], &[], &[]).unwrap();
        assert_eq!(report.reported_findings().count(), 0);
        assert_eq!(
            report.abstentions[0].reason,
            AbstentionReason::NoCorpusEvidence
        );
        let finding = &report.finding_report.findings[0];
        assert!(finding.abstain);
        assert_eq!(finding.status, FindingStatus::Abstained);
        assert!(finding.evidence.is_empty());
    }

    #[test]
    fn builtins_and_custom_recipes_are_deterministic() {
        assert!(!SourceSinkRule::builtin(CodeLanguage::Rust).is_empty());
        let custom = SourceSinkRule::custom(
            CodeLanguage::Rust,
            "recipe",
            vec!["stdin".into()],
            vec!["danger".into()],
            vec!["guard".into()],
            "CWE-20",
            FindingSeverity::Low,
        )
        .unwrap();
        let candidate = TaintCandidate::new(
            "custom.rs",
            1,
            1,
            CodeLanguage::Rust,
            "danger",
            Some("stdin".into()),
            "danger(stdin)",
        )
        .unwrap();
        let report = CodeReviewReport::evaluate(
            "fixture",
            &[candidate],
            &[record("recipe", "one", "CWE-20", "stdin danger sink")],
            &[custom],
        )
        .unwrap();
        let finding = report.reported_findings().next().unwrap();
        assert_eq!(finding.cwe.as_deref(), Some("CWE-20"));
        assert_eq!(finding.severity, FindingSeverity::Low);
    }

    #[test]
    fn report_is_sealed_and_tampering_is_detected() {
        let report = CodeReviewReport::evaluate(
            "fixture",
            &fixtures()[..1],
            &[record("cve", "one", "CWE-78", "request reaches os.system")],
            &[],
        )
        .unwrap();
        let json = report.to_jcs().unwrap();
        assert_eq!(
            CodeReviewReport::verify_json(&json)
                .unwrap()
                .to_jcs()
                .unwrap(),
            json
        );
        let mut value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        value["repository"] = "tampered".into();
        assert!(CodeReviewReport::verify_json(&serde_json::to_vec(&value).unwrap()).is_err());

        let mut value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        value["finding_report"]["findings"][0]["severity"] = "info".into();
        assert!(CodeReviewReport::verify_json(&serde_json::to_vec(&value).unwrap()).is_err());

        let mut reordered = report.clone();
        reordered.ranking[0].similarity = 0.5;
        assert!(reordered.verify().is_err());
    }
}
