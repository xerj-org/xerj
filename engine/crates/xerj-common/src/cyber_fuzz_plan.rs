//! Deterministic `cyber.fuzz_plan` (#2773, #2767, #2769).
//!
//! Ranks parser, decoder, and deserializer entry points from caller-supplied
//! surface signals and cited corpus bugs. Selects seed and dictionary metadata
//! only after a licence-class gate. Deduplicates crashes by a normalized
//! stack hash. Emits harness skeletons as text.
//!
//! Ranked targets and matched crash buckets are emitted as the shared
//! [`crate::cyber_finding::CyberFinding`] (`scenario: FuzzPlan`), citing
//! [`CorpusEvidenceRef`] values, with [`FindingSeverity`] as the only severity
//! type, and sealed by [`CyberFindingReport::finalize`]. This module keeps the
//! ranking, the seed and dictionary selection, the crash dedup and the harness
//! text.
//!
//! This module does not fetch corpora, compile harnesses, run a fuzzer, or
//! send any traffic. Uncited candidates are abstained, never guessed. Hashes
//! are integrity checks, not exploitability claims. Seeds and dictionary tokens
//! from an `ApproachOnly` corpus contribute only hashes and provenance, never
//! corpus bytes, to the report or the harness skeletons.

use crate::cyber_finding::{
    valid_cwe, CorpusEvidenceRef, CyberFinding, CyberFindingReport, CyberScenario, FindingError,
    FindingLocation, FindingSeverity, FindingStatus,
};
use crate::hub::LicenceClass;
use crate::hub_evidence::{jcs_canonicalize, sha256};
use chrono::{DateTime, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub const REPORT_VERSION: &str = "xerj-cyber-fuzz-plan/v1";
pub const STACK_HASH_TOP_K: usize = 8;

const MAX_REPORT_BYTES: usize = 4 * 1024 * 1024;
const MAX_TEXT: usize = 4_096;
const MAX_STACK: usize = 256 * 1024;
const MAX_ITEMS: usize = 256;
/// Leaves room for the `target:` prefix inside the shared 128-character id limit.
const MAX_CANDIDATE_ID: usize = 120;
/// Cited bugs named in a rationale; all of them stay in `evidence`.
const MAX_RATIONALE_CITES: usize = 8;
const TARGET_PREFIX: &str = "target:";
const CRASH_PREFIX: &str = "crash:";
const ABSTAIN_REASON: &str = "no cited corpus evidence; excluded rather than guessed";

#[derive(Debug, thiserror::Error)]
pub enum FuzzPlanError {
    #[error("fuzz plan refused: {0}")]
    InvalidInput(&'static str),
    #[error("fuzz plan refused: seed or dictionary drawn from an Excluded corpus licence")]
    ExcludedCorpusLicence,
    /// Evidence, location and seal refusals come from the shared finding report.
    #[error(transparent)]
    Finding(#[from] FindingError),
    #[error("fuzz plan JSON: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, FuzzPlanError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Parser,
    Decoder,
    Deserializer,
    Other,
}

impl EntryKind {
    fn keyword(self) -> &'static str {
        match self {
            Self::Parser => "parser",
            Self::Decoder => "decoder",
            Self::Deserializer => "deserializer",
            Self::Other => "",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Parser => "parser",
            Self::Decoder => "decoder",
            Self::Deserializer => "deserializer",
            Self::Other => "entry point",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SanitizerKind {
    Address,
    Memory,
    UndefinedBehavior,
    Thread,
    Crash,
    Timeout,
    Unknown,
}

impl SanitizerKind {
    fn as_token(self) -> &'static str {
        match self {
            Self::Address => "address",
            Self::Memory => "memory",
            Self::UndefinedBehavior => "undefined_behavior",
            Self::Thread => "thread",
            Self::Crash => "crash",
            Self::Timeout => "timeout",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessEngine {
    CargoFuzz,
    LibFuzzer,
    AflPlusPlus,
}

/// Cited historical corpus bug. A ranked target must carry at least one.
/// Provenance is the shared [`CorpusEvidenceRef`]; `cwe` and `summary` drive the
/// ranking and the crash matching.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CitedBug {
    pub evidence: CorpusEvidenceRef,
    pub cwe: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceSignals {
    pub untrusted_bytes_input: bool,
    pub unsafe_blocks: u32,
    pub arithmetic_length_parsing: bool,
    pub recursion: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FuzzCandidate {
    pub id: String,
    pub function: String,
    pub file: String,
    pub line: u32,
    pub kind: EntryKind,
    pub signals: SurfaceSignals,
    pub cited_bugs: Vec<CitedBug>,
}

/// Ranking detail for the ranked [`CyberFinding`] named by `finding_id`; the
/// finding holds the location, evidence and rationale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetRanking {
    pub rank: u32,
    pub finding_id: String,
    pub candidate_id: String,
    pub kind: EntryKind,
    pub score: u32,
}

/// An uncited candidate. The abstained [`CyberFinding`] named by `finding_id`
/// carries its location and the same reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbstainedCandidate {
    pub candidate_id: String,
    pub finding_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedCorpusEntry {
    pub name: String,
    pub corpus: String,
    pub record_id: String,
    pub pin_sha: String,
    pub fetched_at: String,
    pub licence_class: LicenceClass,
    pub content_sha256: String,
}

/// A dictionary token as read from a corpus. Only [`select_dictionary`] sees
/// the text; the report carries a [`DictionaryEntry`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DictionaryToken {
    pub token: String,
    pub corpus: String,
    pub record_id: String,
    pub pin_sha: String,
    pub fetched_at: String,
    pub licence_class: LicenceClass,
}

/// A selected dictionary token as the report carries it: its SHA-256 and
/// provenance always, its text only when the corpus licence allows copying
/// (`AdaptWithAttribution`). An `ApproachOnly` token is never reproduced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DictionaryEntry {
    pub token_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub corpus: String,
    pub record_id: String,
    pub pin_sha: String,
    pub fetched_at: String,
    pub licence_class: LicenceClass,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrashInput {
    pub id: String,
    pub sanitizer: SanitizerKind,
    pub signal: String,
    pub stack: String,
}

/// A group of crashes with one normalized stack hash. `severity` is the only
/// severity of the bucket: the [`CyberFinding`] named by `finding_id` carries
/// the same value. A bucket has a finding only when it matches a cited bug and
/// its top frames resolve to a supplied candidate's source location.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrashBucket {
    pub stack_hash: String,
    pub sanitizer: SanitizerKind,
    pub signal: String,
    pub normalized_frames: Vec<String>,
    pub crash_ids: Vec<String>,
    pub matched_bugs: Vec<CitedBug>,
    pub severity: FindingSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessSkeleton {
    pub engine: HarnessEngine,
    pub target_id: String,
    pub filename: String,
    pub source: String,
}

/// Output of [`rank_candidates`]: one finding per candidate, ranked targets
/// first in rank order, then abstentions by candidate id.
#[derive(Debug, Clone)]
pub struct RankedCandidates {
    pub findings: Vec<CyberFinding>,
    pub ranking: Vec<TargetRanking>,
    pub abstained: Vec<AbstainedCandidate>,
}

/// A fuzz plan: the shared sealed report of ranked targets, abstentions and
/// matched crash buckets, plus the ranking, selection, dedup and harness detail
/// specific to this scenario. The shared report holds the only digest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FuzzPlanReport {
    pub report_version: String,
    pub crate_name: String,
    pub finding_report: CyberFindingReport,
    pub ranking: Vec<TargetRanking>,
    pub abstained: Vec<AbstainedCandidate>,
    pub seeds: Vec<SeedCorpusEntry>,
    pub dictionary: Vec<DictionaryEntry>,
    pub crash_buckets: Vec<CrashBucket>,
    pub harnesses: Vec<HarnessSkeleton>,
}

impl FuzzPlanReport {
    /// Build a sealed plan. Candidates without a cited bug are abstained.
    /// An `Excluded` seed or dictionary fails the whole plan.
    pub fn plan(
        crate_name: &str,
        candidates: &[FuzzCandidate],
        seeds: &[SeedCorpusEntry],
        dictionary: &[DictionaryToken],
        crashes: &[CrashInput],
        known_bugs: &[CitedBug],
    ) -> Result<Self> {
        if !valid_slug(crate_name, 64) {
            return Err(FuzzPlanError::InvalidInput(
                "crate_name must be 1..=64 ASCII [A-Za-z0-9_-]",
            ));
        }
        if candidates.len() > MAX_ITEMS
            || seeds.len() > MAX_ITEMS
            || dictionary.len() > MAX_ITEMS
            || crashes.len() > MAX_ITEMS
            || known_bugs.len() > MAX_ITEMS
        {
            return Err(FuzzPlanError::InvalidInput(
                "fuzz plan input exceeds the item limit",
            ));
        }
        let RankedCandidates {
            mut findings,
            ranking,
            abstained,
        } = rank_candidates(candidates)?;
        let seeds = select_seeds(seeds)?;
        let dictionary = select_dictionary(dictionary)?;
        let mut crash_buckets = dedup_crashes(crashes, known_bugs)?;
        let harnesses = generate_harnesses(&findings)?;
        findings.extend(crash_findings(&mut crash_buckets, candidates));
        let report = Self {
            report_version: REPORT_VERSION.to_string(),
            crate_name: crate_name.to_string(),
            finding_report: CyberFindingReport::finalize(session_id(crate_name), findings)?,
            ranking,
            abstained,
            seeds,
            dictionary,
            crash_buckets,
            harnesses,
        };
        report.to_jcs()?;
        Ok(report)
    }

    /// Re-check the shared report (digest, evidence) and that the ranking,
    /// abstentions, crash buckets, selections and harnesses still describe it.
    pub fn verify(&self) -> Result<()> {
        if self.report_version != REPORT_VERSION {
            return Err(FuzzPlanError::InvalidInput("unsupported report_version"));
        }
        if self.finding_report.session_id != session_id(&self.crate_name)
            || self.finding_report.scope.is_some()
        {
            return Err(FuzzPlanError::InvalidInput("fuzz plan report metadata"));
        }
        self.finding_report.to_jcs()?;
        self.check_findings()?;
        for seed in &self.seeds {
            if seed.licence_class == LicenceClass::Excluded {
                return Err(FuzzPlanError::ExcludedCorpusLicence);
            }
        }
        for entry in &self.dictionary {
            if entry.licence_class == LicenceClass::Excluded {
                return Err(FuzzPlanError::ExcludedCorpusLicence);
            }
            let reproduces_text = entry.token.is_some();
            let text_allowed = entry.licence_class == LicenceClass::AdaptWithAttribution;
            if (reproduces_text && !text_allowed)
                || entry
                    .token
                    .as_deref()
                    .is_some_and(|token| sha256(token.as_bytes()) != entry.token_sha256)
                || !hex_lower(&entry.token_sha256, 64)
            {
                return Err(FuzzPlanError::InvalidInput(
                    "dictionary entry reproduces text its licence does not allow",
                ));
            }
        }
        Ok(())
    }

    fn check_findings(&self) -> Result<()> {
        let mismatch = FuzzPlanError::InvalidInput("plan detail diverges from the sealed findings");
        let findings = &self.finding_report.findings;
        let by_id: BTreeMap<&str, &CyberFinding> =
            findings.iter().map(|f| (f.id.as_str(), f)).collect();
        let mut claimed = BTreeSet::new();
        let mut previous_score = u32::MAX;
        for (index, rank) in self.ranking.iter().enumerate() {
            let Some(finding) = by_id.get(rank.finding_id.as_str()) else {
                return Err(mismatch);
            };
            let consistent = claimed.insert(rank.finding_id.as_str())
                && usize::try_from(rank.rank).is_ok_and(|r| r == index + 1)
                && rank.finding_id == format!("{TARGET_PREFIX}{}", rank.candidate_id)
                && rank.score <= previous_score
                && finding.scenario == CyberScenario::FuzzPlan
                && !finding.abstain
                && !finding.evidence.is_empty()
                && matches!(finding.location, FindingLocation::SourceSpan { .. });
            if !consistent {
                return Err(mismatch);
            }
            previous_score = rank.score;
        }
        for abstained in &self.abstained {
            let Some(finding) = by_id.get(abstained.finding_id.as_str()) else {
                return Err(mismatch);
            };
            let consistent = claimed.insert(abstained.finding_id.as_str())
                && abstained.finding_id == format!("{TARGET_PREFIX}{}", abstained.candidate_id)
                && finding.scenario == CyberScenario::FuzzPlan
                && finding.abstain
                && finding.rationale == abstained.reason;
            if !consistent {
                return Err(mismatch);
            }
        }
        for bucket in &self.crash_buckets {
            let Some(id) = &bucket.finding_id else {
                continue;
            };
            let Some(finding) = by_id.get(id.as_str()) else {
                return Err(mismatch);
            };
            let consistent = claimed.insert(id.as_str())
                && finding.scenario == CyberScenario::FuzzPlan
                && !finding.abstain
                && finding.severity == bucket.severity
                && finding.evidence.len() == dedup_evidence(&bucket.matched_bugs).len();
            if !consistent {
                return Err(mismatch);
            }
        }
        if claimed.len() != findings.len() {
            return Err(mismatch);
        }
        let targets: BTreeSet<&str> = self
            .ranking
            .iter()
            .map(|rank| rank.candidate_id.as_str())
            .collect();
        if self.harnesses.len() != self.ranking.len() * 3
            || self
                .harnesses
                .iter()
                .any(|h| !targets.contains(h.target_id.as_str()))
        {
            return Err(mismatch);
        }
        Ok(())
    }

    pub fn to_jcs(&self) -> Result<Vec<u8>> {
        self.verify()?;
        let out = jcs_canonicalize(self)
            .map_err(|_| FuzzPlanError::InvalidInput("report canonicalization failed"))?;
        if out.len() > MAX_REPORT_BYTES {
            return Err(FuzzPlanError::InvalidInput("report exceeds size limit"));
        }
        Ok(out)
    }

    pub fn verify_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_REPORT_BYTES {
            return Err(FuzzPlanError::InvalidInput("report exceeds size limit"));
        }
        let report: Self = serde_json::from_slice(bytes)?;
        report.verify()?;
        Ok(report)
    }
}

fn session_id(crate_name: &str) -> String {
    format!("fuzz-plan:{crate_name}")
}

fn location(candidate: &FuzzCandidate) -> FindingLocation {
    FindingLocation::SourceSpan {
        file: candidate.file.clone(),
        line_start: candidate.line,
        line_end: candidate.line,
        sink: Some(candidate.function.clone()),
        taint_source: None,
    }
}

/// Distinct corpus records among `bugs`, in first-seen order.
fn dedup_evidence(bugs: &[CitedBug]) -> Vec<CorpusEvidenceRef> {
    let mut seen = HashSet::new();
    bugs.iter()
        .map(|bug| &bug.evidence)
        .filter(|e| seen.insert((&e.corpus, &e.record_id, e.kind, &e.pin_sha)))
        .cloned()
        .collect()
}

/// The CWE all cited bugs agree on; none when they differ.
fn common_cwe(bugs: &[CitedBug]) -> Option<String> {
    let first = bugs.first()?;
    bugs.iter()
        .all(|bug| bug.cwe == first.cwe)
        .then(|| first.cwe.clone())
}

fn cite_list(bugs: &[CitedBug]) -> String {
    let mut cites = bugs
        .iter()
        .take(MAX_RATIONALE_CITES)
        .map(|bug| {
            format!(
                "{}:{} ({})",
                bug.evidence.corpus, bug.evidence.record_id, bug.cwe
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    if bugs.len() > MAX_RATIONALE_CITES {
        cites.push_str(&format!("; and {} more", bugs.len() - MAX_RATIONALE_CITES));
    }
    cites
}

/// Findings for the crash buckets that match a cited bug and whose top frames
/// resolve to a supplied candidate; each such bucket records its finding id.
fn crash_findings(buckets: &mut [CrashBucket], candidates: &[FuzzCandidate]) -> Vec<CyberFinding> {
    let mut findings = Vec::new();
    for bucket in buckets {
        if bucket.matched_bugs.is_empty() {
            continue;
        }
        let Some(candidate) = resolve_candidate(&bucket.normalized_frames, candidates) else {
            continue;
        };
        let id = format!("{CRASH_PREFIX}{}", &bucket.stack_hash[..16]);
        findings.push(CyberFinding {
            id: id.clone(),
            scenario: CyberScenario::FuzzPlan,
            title: format!(
                "Crash bucket {} matches {} cited corpus bug(s)",
                &bucket.stack_hash[..8],
                dedup_evidence(&bucket.matched_bugs).len()
            ),
            cwe: common_cwe(&bucket.matched_bugs),
            location: location(candidate),
            severity: bucket.severity,
            cvss_vector: None,
            cvss_score: None,
            evidence: dedup_evidence(&bucket.matched_bugs),
            status: FindingStatus::Candidate,
            confidence: None,
            abstain: false,
            rationale: format!(
                "sanitizer {} signal {}; {} crash input(s) share this normalized stack; cited {}. A matched bucket is a candidate to triage, not a confirmed vulnerability; nothing was compiled or run here.",
                bucket.sanitizer.as_token(),
                bucket.signal,
                bucket.crash_ids.len(),
                cite_list(&bucket.matched_bugs),
            ),
        });
        bucket.finding_id = Some(id);
    }
    findings
}

/// The candidate whose function the earliest top frame names; ties go to the
/// lowest candidate id so the result never depends on input order.
fn resolve_candidate<'a>(
    frames: &[String],
    candidates: &'a [FuzzCandidate],
) -> Option<&'a FuzzCandidate> {
    frames.iter().find_map(|frame| {
        let symbol = frame.split_whitespace().next()?;
        candidates
            .iter()
            .filter(|c| {
                c.function == symbol
                    || symbol.ends_with(&format!("::{}", c.function))
                    || c.function.ends_with(&format!("::{symbol}"))
            })
            .min_by(|a, b| a.id.cmp(&b.id))
    })
}

/// Rank candidates with cited bugs. Others are abstained, not guessed.
pub fn rank_candidates(candidates: &[FuzzCandidate]) -> Result<RankedCandidates> {
    let mut ranked = Vec::new();
    let mut abstained = Vec::new();
    let mut seen = BTreeSet::new();
    for candidate in candidates {
        validate_candidate(candidate)?;
        if !seen.insert(candidate.id.clone()) {
            return Err(FuzzPlanError::InvalidInput("duplicate candidate id"));
        }
        if candidate.cited_bugs.is_empty() {
            abstained.push(candidate);
            continue;
        }
        let mut cited = candidate.cited_bugs.clone();
        cited.sort_by(|a, b| {
            a.evidence
                .corpus
                .cmp(&b.evidence.corpus)
                .then_with(|| a.evidence.record_id.cmp(&b.evidence.record_id))
        });
        let similarity = cited
            .iter()
            .map(|bug| bug_similarity(candidate, bug))
            .sum::<u32>()
            .min(40);
        let score = surface_score(&candidate.signals) + similarity;
        ranked.push((score, similarity, cited, candidate));
    }
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.3.function.cmp(&b.3.function))
            .then_with(|| a.3.file.cmp(&b.3.file))
            .then_with(|| a.3.line.cmp(&b.3.line))
            .then_with(|| a.3.id.cmp(&b.3.id))
    });
    abstained.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.function.cmp(&b.function)));

    let mut findings = Vec::with_capacity(ranked.len() + abstained.len());
    let mut ranking = Vec::with_capacity(ranked.len());
    for (idx, (score, similarity, cited, candidate)) in ranked.into_iter().enumerate() {
        let rank = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        let finding_id = format!("{TARGET_PREFIX}{}", candidate.id);
        findings.push(CyberFinding {
            id: finding_id.clone(),
            scenario: CyberScenario::FuzzPlan,
            title: format!(
                "Fuzz target {} ({})",
                candidate.function,
                candidate.kind.label()
            ),
            cwe: common_cwe(&cited),
            location: location(candidate),
            severity: FindingSeverity::Info,
            cvss_vector: None,
            cvss_score: None,
            evidence: dedup_evidence(&cited),
            status: FindingStatus::Candidate,
            confidence: None,
            abstain: false,
            rationale: rationale(rank, score, candidate, &cited, similarity),
        });
        ranking.push(TargetRanking {
            rank,
            finding_id,
            candidate_id: candidate.id.clone(),
            kind: candidate.kind,
            score,
        });
    }
    let mut abstentions = Vec::with_capacity(abstained.len());
    for candidate in abstained {
        let finding_id = format!("{TARGET_PREFIX}{}", candidate.id);
        findings.push(CyberFinding {
            id: finding_id.clone(),
            scenario: CyberScenario::FuzzPlan,
            title: format!("Abstained: {} has no cited corpus bug", candidate.function),
            cwe: None,
            location: location(candidate),
            severity: FindingSeverity::Info,
            cvss_vector: None,
            cvss_score: None,
            evidence: Vec::new(),
            status: FindingStatus::Abstained,
            confidence: None,
            abstain: true,
            rationale: ABSTAIN_REASON.to_string(),
        });
        abstentions.push(AbstainedCandidate {
            candidate_id: candidate.id.clone(),
            finding_id,
            reason: ABSTAIN_REASON.to_string(),
        });
    }
    Ok(RankedCandidates {
        findings,
        ranking,
        abstained: abstentions,
    })
}

fn surface_score(signals: &SurfaceSignals) -> u32 {
    u32::from(signals.untrusted_bytes_input) * 40
        + signals.unsafe_blocks.min(3) * 10
        + u32::from(signals.arithmetic_length_parsing) * 20
        + u32::from(signals.recursion) * 15
}

fn bug_similarity(candidate: &FuzzCandidate, bug: &CitedBug) -> u32 {
    let func = ident_tokens(&candidate.function);
    let summary = ident_tokens(&bug.summary);
    let shared = func.intersection(&summary).count() as u32;
    let mut score = shared.min(3) * 5;
    let kind = candidate.kind.keyword();
    if !kind.is_empty() && bug.summary.to_ascii_lowercase().contains(kind) {
        score += 10;
    }
    score
}

fn rationale(
    rank: u32,
    score: u32,
    candidate: &FuzzCandidate,
    cited_bugs: &[CitedBug],
    similarity: u32,
) -> String {
    format!(
        "rank {rank}: score {score} from untrusted_input={} unsafe_blocks={} arithmetic_length={} recursion={} corpus_similarity={similarity}; cited {}",
        candidate.signals.untrusted_bytes_input,
        candidate.signals.unsafe_blocks,
        candidate.signals.arithmetic_length_parsing,
        candidate.signals.recursion,
        cite_list(cited_bugs),
    )
}

/// Refuse `Excluded` seeds. Provenance (`pin_sha`, `fetched_at`) is retained.
pub fn select_seeds(seeds: &[SeedCorpusEntry]) -> Result<Vec<SeedCorpusEntry>> {
    let mut out = Vec::with_capacity(seeds.len());
    let mut seen = BTreeSet::new();
    for seed in seeds {
        validate_seed(seed)?;
        if !seen.insert((
            seed.corpus.clone(),
            seed.record_id.clone(),
            seed.name.clone(),
        )) {
            return Err(FuzzPlanError::InvalidInput("duplicate seed identity"));
        }
        out.push(seed.clone());
    }
    out.sort_by(|a, b| {
        a.corpus
            .cmp(&b.corpus)
            .then_with(|| a.record_id.cmp(&b.record_id))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

/// Refuse `Excluded` dictionary tokens. Provenance is retained; the token
/// text is kept only when the corpus licence allows copying it, so an
/// `ApproachOnly` token contributes just its SHA-256 and provenance.
pub fn select_dictionary(tokens: &[DictionaryToken]) -> Result<Vec<DictionaryEntry>> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut seen = BTreeSet::new();
    for token in tokens {
        validate_dictionary(token)?;
        if !seen.insert((
            token.corpus.clone(),
            token.record_id.clone(),
            token.token.clone(),
        )) {
            return Err(FuzzPlanError::InvalidInput("duplicate dictionary token"));
        }
        out.push(DictionaryEntry {
            token_sha256: sha256(token.token.as_bytes()),
            token: (token.licence_class == LicenceClass::AdaptWithAttribution)
                .then(|| token.token.clone()),
            corpus: token.corpus.clone(),
            record_id: token.record_id.clone(),
            pin_sha: token.pin_sha.clone(),
            fetched_at: token.fetched_at.clone(),
            licence_class: token.licence_class,
        });
    }
    out.sort_by(|a, b| {
        a.corpus
            .cmp(&b.corpus)
            .then_with(|| a.record_id.cmp(&b.record_id))
            .then_with(|| a.token_sha256.cmp(&b.token_sha256))
    });
    Ok(out)
}

type CrashKey = (SanitizerKind, String, String);

struct CrashGroup {
    frames: Vec<String>,
    ids: Vec<String>,
}

/// Same crash set, any input order, same dedup buckets.
pub fn dedup_crashes(crashes: &[CrashInput], known_bugs: &[CitedBug]) -> Result<Vec<CrashBucket>> {
    for bug in known_bugs {
        validate_bug(bug)?;
    }
    let mut groups: BTreeMap<CrashKey, CrashGroup> = BTreeMap::new();
    let mut seen_ids = BTreeSet::new();
    for crash in crashes {
        validate_crash(crash)?;
        if !seen_ids.insert(crash.id.clone()) {
            return Err(FuzzPlanError::InvalidInput("duplicate crash id"));
        }
        let frames = normalize_stack(&crash.stack);
        let signal = normalize_signal(&crash.signal);
        let hash = stack_hash(crash.sanitizer, &signal, &frames);
        let entry = groups
            .entry((crash.sanitizer, signal, hash))
            .or_insert_with(|| CrashGroup {
                frames,
                ids: Vec::new(),
            });
        entry.ids.push(crash.id.clone());
    }
    let mut buckets = Vec::with_capacity(groups.len());
    for ((sanitizer, signal, stack_hash), mut group) in groups {
        group.ids.sort();
        let crash_ids = group.ids;
        let frames = group.frames;
        let mut matched_bugs: Vec<CitedBug> = known_bugs
            .iter()
            .filter(|bug| bug_matches_frames(bug, &frames))
            .cloned()
            .collect();
        matched_bugs.sort_by(|a, b| {
            a.evidence
                .corpus
                .cmp(&b.evidence.corpus)
                .then_with(|| a.evidence.record_id.cmp(&b.evidence.record_id))
        });
        matched_bugs.dedup_by(|a, b| {
            a.evidence.corpus == b.evidence.corpus && a.evidence.record_id == b.evidence.record_id
        });
        let severity = crash_severity(sanitizer, &signal, &matched_bugs);
        buckets.push(CrashBucket {
            stack_hash,
            sanitizer,
            signal,
            normalized_frames: frames,
            crash_ids,
            matched_bugs,
            severity,
            finding_id: None,
        });
    }
    Ok(buckets)
}

pub fn normalize_stack(raw: &str) -> Vec<String> {
    let mut frames = Vec::new();
    for line in raw.lines() {
        if let Some(frame) = normalize_frame_line(line) {
            frames.push(frame);
            if frames.len() == STACK_HASH_TOP_K {
                break;
            }
        }
    }
    frames
}

pub fn normalize_frame_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_TEXT {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("error:")
        || lower.starts_with("summary:")
        || lower.starts_with("warning:")
        || lower.starts_with("stack backtrace")
        || lower.starts_with("note:")
    {
        return None;
    }
    let stripped = strip_column_jitter(&strip_pid_markers(&strip_hex_addresses(&strip_build_ids(
        trimmed,
    ))));
    let mut tokens: Vec<&str> = stripped.split_whitespace().collect();
    while let Some(tok) = tokens.first().copied() {
        let bare = tok.trim_matches(|c: char| c == '#' || c == ':' || c == ',');
        if bare.is_empty() || bare.bytes().all(|b| b.is_ascii_digit()) {
            tokens.remove(0);
            continue;
        }
        if bare.eq_ignore_ascii_case("in") || bare.eq_ignore_ascii_case("at") {
            tokens.remove(0);
            continue;
        }
        break;
    }
    tokens.retain(|tok| {
        let bare = tok.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '+' | ':'));
        !(bare.len() >= 8 && bare.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    if tokens.is_empty() {
        return None;
    }
    let joined = tokens.join(" ");
    if !joined.chars().any(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(joined)
}

fn stack_hash(sanitizer: SanitizerKind, signal: &str, frames: &[String]) -> String {
    let mut pre = String::new();
    pre.push_str(sanitizer.as_token());
    pre.push('\n');
    pre.push_str(signal);
    pre.push('\n');
    for frame in frames.iter().take(STACK_HASH_TOP_K) {
        pre.push_str(frame);
        pre.push('\n');
    }
    sha256(pre.as_bytes())
}

fn normalize_signal(signal: &str) -> String {
    signal
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// The one severity of a crash bucket, from the sanitizer and signal, raised to
/// critical when a matched corpus bug is a memory-corruption CWE.
fn crash_severity(sanitizer: SanitizerKind, signal: &str, matched: &[CitedBug]) -> FindingSeverity {
    let mut severity = match sanitizer {
        SanitizerKind::Address => {
            if contains_any(
                signal,
                &[
                    "heap-buffer-overflow",
                    "stack-buffer-overflow",
                    "use-after-free",
                    "double-free",
                    "heap-use-after-free",
                    "stack-use-after-return",
                ],
            ) {
                FindingSeverity::Critical
            } else {
                FindingSeverity::High
            }
        }
        SanitizerKind::Memory => FindingSeverity::High,
        SanitizerKind::UndefinedBehavior => {
            if signal.contains("overflow") || signal.contains("shift") {
                FindingSeverity::High
            } else {
                FindingSeverity::Medium
            }
        }
        SanitizerKind::Thread | SanitizerKind::Timeout => FindingSeverity::Medium,
        SanitizerKind::Crash => {
            if signal.contains("sigsegv") || signal.contains("sigbus") {
                FindingSeverity::High
            } else if signal.contains("sigabrt") {
                FindingSeverity::Medium
            } else {
                FindingSeverity::Low
            }
        }
        SanitizerKind::Unknown => FindingSeverity::Low,
    };
    for bug in matched {
        if memory_corruption_cwe(&bug.cwe) {
            severity = FindingSeverity::Critical;
        }
    }
    severity
}

fn memory_corruption_cwe(cwe: &str) -> bool {
    matches!(
        cwe,
        "CWE-119"
            | "CWE-120"
            | "CWE-121"
            | "CWE-122"
            | "CWE-124"
            | "CWE-125"
            | "CWE-415"
            | "CWE-416"
            | "CWE-787"
    )
}

fn contains_any(hay: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| hay.contains(needle))
}

fn bug_matches_frames(bug: &CitedBug, frames: &[String]) -> bool {
    if frames
        .iter()
        .any(|frame| contains_token(frame, &bug.evidence.record_id))
    {
        return true;
    }
    let symbols = match_symbols(bug);
    if symbols.is_empty() {
        return false;
    }
    frames.iter().any(|frame| {
        symbols
            .iter()
            .any(|symbol| frame_contains_symbol(frame, symbol))
    })
}

fn match_symbols(bug: &CitedBug) -> Vec<String> {
    let mut symbols = Vec::new();
    let mut rest = bug.summary.as_str();
    while let Some(start) = rest.find('`') {
        rest = &rest[start + 1..];
        if let Some(end) = rest.find('`') {
            let symbol = &rest[..end];
            if valid_symbol(symbol) {
                symbols.push(symbol.to_string());
            }
            rest = &rest[end + 1..];
        } else {
            break;
        }
    }
    for token in bug
        .summary
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
    {
        if (token.contains('_') || token.contains("::")) && valid_symbol(token) {
            symbols.push(token.to_string());
        }
    }
    symbols.sort();
    symbols.dedup();
    symbols
}

fn frame_contains_symbol(frame: &str, symbol: &str) -> bool {
    frame
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | '(' | ')' | ',' | '+'))
        .flat_map(|token| token.split("::"))
        .any(|token| token == symbol)
}

fn contains_token(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    hay.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.')))
        .any(|token| token == needle)
}

/// Text skeletons only. This function does not compile or execute them.
/// One set per ranked target finding; abstentions and crash findings get none.
/// Only the target's function, file and line reach the text: no seed, token or
/// other corpus content does.
pub fn generate_harnesses(findings: &[CyberFinding]) -> Result<Vec<HarnessSkeleton>> {
    let mut out = Vec::with_capacity(findings.len().saturating_mul(3));
    for finding in findings {
        if finding.abstain {
            continue;
        }
        let Some(candidate_id) = finding.id.strip_prefix(TARGET_PREFIX) else {
            continue;
        };
        let FindingLocation::SourceSpan {
            file,
            line_start: line,
            sink: Some(function),
            ..
        } = &finding.location
        else {
            continue;
        };
        if !valid_function(function) || !valid_id(candidate_id) {
            return Err(FuzzPlanError::InvalidInput(
                "harness target has an unsafe function or id",
            ));
        }
        let c_symbol = function.replace("::", "_");
        out.push(HarnessSkeleton {
            engine: HarnessEngine::CargoFuzz,
            target_id: candidate_id.to_string(),
            filename: format!("fuzz/cargo/{candidate_id}.rs"),
            source: format!(
                "#![no_main]\n\n// Target: {function} ({file}:{line})\n// Generated by {REPORT_VERSION}. Skeleton only; not compiled or executed here.\nlibfuzzer_sys::fuzz_target!(|data: &[u8]| {{\n    let _ = {function}(data);\n}});\n",
            ),
        });
        out.push(HarnessSkeleton {
            engine: HarnessEngine::LibFuzzer,
            target_id: candidate_id.to_string(),
            filename: format!("fuzz/libfuzzer/{candidate_id}.c"),
            source: format!(
                "#include <stdint.h>\n#include <stddef.h>\n\n/* Target: {function} ({file}:{line}) */\n/* Generated by {REPORT_VERSION}. Skeleton only; not compiled or executed here. */\nextern int {c_symbol}(const uint8_t *data, size_t size);\n\nint LLVMFuzzerTestOneInput(const uint8_t *data, size_t size) {{\n    (void){c_symbol}(data, size);\n    return 0;\n}}\n",
            ),
        });
        out.push(HarnessSkeleton {
            engine: HarnessEngine::AflPlusPlus,
            target_id: candidate_id.to_string(),
            filename: format!("fuzz/afl/{candidate_id}.rs"),
            source: format!(
                "// Target: {function} ({file}:{line})\n// Generated by {REPORT_VERSION}. Skeleton only; not compiled or executed here.\nfn main() {{\n    afl::fuzz!(|data: &[u8]| {{\n        let _ = {function}(data);\n    }});\n}}\n",
            ),
        });
    }
    Ok(out)
}

fn validate_candidate(candidate: &FuzzCandidate) -> Result<()> {
    if !valid_id(&candidate.id) || candidate.id.len() > MAX_CANDIDATE_ID {
        return Err(FuzzPlanError::InvalidInput(
            "candidate id must be 1..=120 ASCII [A-Za-z0-9_.:-]",
        ));
    }
    if !valid_function(&candidate.function)
        || !valid_rel_path(&candidate.file)
        || candidate.line == 0
    {
        return Err(FuzzPlanError::InvalidInput(
            "candidate function, file, or line is invalid",
        ));
    }
    if candidate.cited_bugs.len() > MAX_ITEMS {
        return Err(FuzzPlanError::InvalidInput("too many cited bugs"));
    }
    for bug in &candidate.cited_bugs {
        validate_bug(bug)?;
    }
    Ok(())
}

fn validate_bug(bug: &CitedBug) -> Result<()> {
    if !valid_slug(&bug.evidence.corpus, 128)
        || !valid_id(&bug.evidence.record_id)
        || !valid_cwe(&bug.cwe)
    {
        return Err(FuzzPlanError::InvalidInput(
            "corpus bug corpus, record_id, or cwe is invalid",
        ));
    }
    if !valid_line(&bug.summary) {
        return Err(FuzzPlanError::InvalidInput(
            "corpus bug summary must be non-empty single-line text",
        ));
    }
    // The shared finding schema validates the pin, fetch date and pinned
    // citation when the bug is cited by a finding; a byte-exact citation is
    // required of every bug here.
    if bug.evidence.pinned_citation.is_none() {
        return Err(FuzzPlanError::InvalidInput(
            "corpus bug evidence requires a pinned citation",
        ));
    }
    Ok(())
}

fn validate_seed(seed: &SeedCorpusEntry) -> Result<()> {
    if seed.licence_class == LicenceClass::Excluded {
        return Err(FuzzPlanError::ExcludedCorpusLicence);
    }
    if !valid_slug(&seed.name, 128) || !valid_slug(&seed.corpus, 128) || !valid_id(&seed.record_id)
    {
        return Err(FuzzPlanError::InvalidInput("seed identity is invalid"));
    }
    if !hex_lower(&seed.content_sha256, 64) {
        return Err(FuzzPlanError::InvalidInput(
            "seed content_sha256 must be 64 lowercase hex characters",
        ));
    }
    validate_pin(&seed.pin_sha, &seed.fetched_at)
}

fn validate_dictionary(token: &DictionaryToken) -> Result<()> {
    if token.licence_class == LicenceClass::Excluded {
        return Err(FuzzPlanError::ExcludedCorpusLicence);
    }
    if !valid_token(&token.token) || !valid_slug(&token.corpus, 128) || !valid_id(&token.record_id)
    {
        return Err(FuzzPlanError::InvalidInput("dictionary token is invalid"));
    }
    validate_pin(&token.pin_sha, &token.fetched_at)
}

fn validate_crash(crash: &CrashInput) -> Result<()> {
    if !valid_id(&crash.id) || !valid_line(&crash.signal) || crash.stack.len() > MAX_STACK {
        return Err(FuzzPlanError::InvalidInput(
            "crash id, signal, or stack is invalid",
        ));
    }
    if crash
        .stack
        .chars()
        .any(|c| c != '\n' && c != '\r' && c != '\t' && (c < ' ' || c == '\u{7f}'))
    {
        return Err(FuzzPlanError::InvalidInput(
            "crash stack contains control characters",
        ));
    }
    Ok(())
}

fn validate_pin(pin_sha: &str, fetched_at: &str) -> Result<()> {
    if !hex_lower(pin_sha, 40) {
        return Err(FuzzPlanError::InvalidInput(
            "pin_sha must be a 40-character lowercase hex git SHA",
        ));
    }
    if !valid_fetched_at(fetched_at) {
        return Err(FuzzPlanError::InvalidInput(
            "fetched_at must be YYYY-MM-DD or RFC 3339",
        ));
    }
    Ok(())
}

fn valid_fetched_at(value: &str) -> bool {
    NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
        || DateTime::parse_from_rfc3339(value).is_ok()
}

fn valid_slug(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn valid_function(value: &str) -> bool {
    let mut parts = value.split("::");
    let Some(first) = parts.next() else {
        return false;
    };
    valid_ident(first) && parts.all(valid_ident) && value.len() <= 256
}

fn valid_ident(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {
            chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
        }
        _ => false,
    }
}

fn valid_symbol(value: &str) -> bool {
    valid_function(value) && value.len() >= 3 && value.len() <= 128
}

fn valid_rel_path(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.contains(['\\', ':', '\0'])
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn valid_line(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_TEXT
        && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.chars().any(|c| c.is_control() || c == '\u{7f}')
}

fn hex_lower(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn ident_tokens(value: &str) -> BTreeSet<String> {
    value
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| token.len() >= 3 && !is_stopword(&token.to_ascii_lowercase()))
        .map(|token| token.to_ascii_lowercase())
        .collect()
}

fn is_stopword(value: &str) -> bool {
    matches!(
        value,
        "the"
            | "and"
            | "for"
            | "with"
            | "from"
            | "into"
            | "bug"
            | "crash"
            | "overflow"
            | "buffer"
            | "heap"
            | "stack"
            | "in"
            | "of"
            | "to"
            | "on"
            | "by"
            | "a"
            | "an"
            | "via"
            | "historical"
    )
}

fn strip_build_ids(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if lower[i..].starts_with("(buildid:") {
            if let Some(end) = value[i..].find(')') {
                i += end + 1;
                continue;
            }
        }
        if lower[i..].starts_with("buildid:") {
            let mut j = i + "buildid:".len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let start = j;
            while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            if j > start {
                i = j;
                continue;
            }
        }
        let ch = value[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_hex_addresses(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '+' && chars.peek() == Some(&'0') {
            let mut look = chars.clone();
            look.next();
            if matches!(look.next(), Some('x' | 'X'))
                && look.next().is_some_and(|c| c.is_ascii_hexdigit())
            {
                chars.next();
                chars.next();
                while chars.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                    chars.next();
                }
                continue;
            }
        }
        if ch == '0' && matches!(chars.peek(), Some('x' | 'X')) {
            let mut look = chars.clone();
            look.next();
            if look.next().is_some_and(|c| c.is_ascii_hexdigit()) {
                chars.next();
                while chars.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                    chars.next();
                }
                continue;
            }
        }
        out.push(ch);
    }
    out
}

fn strip_pid_markers(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' && i + 1 < bytes.len() && bytes[i + 1] == b'=' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 2 && j + 1 < bytes.len() && bytes[j] == b'=' && bytes[j + 1] == b'=' {
                i = j + 2;
                continue;
            }
        }
        let ch = value[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_column_jitter(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b':' {
                let mut k = j + 1;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                if k > j + 1 {
                    out.push_str(&value[i..j]);
                    i = k;
                    continue;
                }
            }
        }
        let ch = value[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cyber_finding::EvidenceKind;
    use crate::hub_evidence::PinnedCitation;

    const PIN: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER_PIN: &str = "abcdef0123456789abcdef0123456789abcdef01";

    fn citation(corpus: &str, commit: &str) -> PinnedCitation {
        PinnedCitation::from_bytes(
            corpus.into(),
            "example/repo".into(),
            commit.into(),
            "src/parser.rs".into(),
            b"fn parse_length(data: &[u8]) -> usize { data.len() }\n",
            3..14,
        )
        .unwrap()
    }

    fn bug(corpus: &str, record_id: &str, summary: &str) -> CitedBug {
        CitedBug {
            evidence: CorpusEvidenceRef {
                corpus: corpus.into(),
                record_id: record_id.into(),
                kind: EvidenceKind::Advisory,
                pin_sha: PIN.into(),
                fetched_at: "2026-01-15".into(),
                pinned_citation: Some(citation(corpus, PIN)),
            },
            cwe: "CWE-122".into(),
            summary: summary.into(),
        }
    }

    fn candidate(
        id: &str,
        function: &str,
        kind: EntryKind,
        signals: SurfaceSignals,
        cited: Vec<CitedBug>,
    ) -> FuzzCandidate {
        FuzzCandidate {
            id: id.into(),
            function: function.into(),
            file: "src/parser.rs".into(),
            line: 42,
            kind,
            signals,
            cited_bugs: cited,
        }
    }

    fn signals(
        untrusted: bool,
        unsafe_blocks: u32,
        arithmetic: bool,
        recursion: bool,
    ) -> SurfaceSignals {
        SurfaceSignals {
            untrusted_bytes_input: untrusted,
            unsafe_blocks,
            arithmetic_length_parsing: arithmetic,
            recursion,
        }
    }

    fn seed(name: &str, licence: LicenceClass) -> SeedCorpusEntry {
        SeedCorpusEntry {
            name: name.into(),
            corpus: "oss-fuzz".into(),
            record_id: "seed-1".into(),
            pin_sha: PIN.into(),
            fetched_at: "2026-02-01T00:00:00Z".into(),
            licence_class: licence,
            content_sha256: "a".repeat(64),
        }
    }

    fn dict(token: &str, licence: LicenceClass) -> DictionaryToken {
        DictionaryToken {
            token: token.into(),
            corpus: "oss-fuzz".into(),
            record_id: "dict-1".into(),
            pin_sha: OTHER_PIN.into(),
            fetched_at: "2026-02-02".into(),
            licence_class: licence,
        }
    }

    #[test]
    fn ranking_cites_bugs_and_abstains_without_corpus_evidence() {
        let cited = bug(
            "oss-fuzz",
            "OSV-2020-1",
            "historical heap overflow in parser `parse_length`",
        );
        let strong = candidate(
            "parse-length",
            "parse_length",
            EntryKind::Parser,
            signals(true, 2, true, true),
            vec![cited],
        );
        let weak = candidate(
            "decode-header",
            "decode_header",
            EntryKind::Decoder,
            signals(true, 0, false, false),
            vec![bug(
                "oss-fuzz",
                "OSV-2021-9",
                "decoder length bug in `decode_header`",
            )],
        );
        let uncited = candidate(
            "helper",
            "helper_fn",
            EntryKind::Other,
            signals(true, 3, true, true),
            Vec::new(),
        );
        let forward = vec![strong.clone(), uncited.clone(), weak.clone()];
        let mut reverse = forward.clone();
        reverse.reverse();
        let a = rank_candidates(&forward).unwrap();
        let b = rank_candidates(&reverse).unwrap();
        assert_eq!(a.ranking.len(), 2);
        assert_eq!(a.ranking[0].candidate_id, "parse-length");
        assert_eq!(a.ranking[0].rank, 1);
        assert!(a.ranking[0].score > a.ranking[1].score);
        let (ranked, rest) = a.findings.split_at(2);
        assert!(ranked.iter().all(|f| f.scenario == CyberScenario::FuzzPlan
            && f.severity == FindingSeverity::Info
            && !f.rationale.is_empty()
            && !f.evidence.is_empty()));
        assert_eq!(ranked[0].id, "target:parse-length");
        assert_eq!(ranked[0].cwe.as_deref(), Some("CWE-122"));
        assert_eq!(ranked[0].evidence[0].kind, EvidenceKind::Advisory);
        assert!(ranked[0].rationale.contains("oss-fuzz:OSV-2020-1"));
        assert!(matches!(
            &ranked[0].location,
            FindingLocation::SourceSpan { file, line_start: 42, line_end: 42, sink: Some(sink), .. }
                if file == "src/parser.rs" && sink == "parse_length"
        ));
        assert_eq!(rest.len(), 1);
        assert!(rest[0].abstain && rest[0].evidence.is_empty());
        assert_eq!(a.abstained, b.abstained);
        assert_eq!(a.abstained[0].candidate_id, "helper");
        assert_eq!(a.abstained[0].finding_id, rest[0].id);
        assert_eq!(a.abstained[0].reason, ABSTAIN_REASON);
        assert_eq!(a.ranking, b.ranking);
        assert_eq!(
            serde_json::to_value(&a.findings).unwrap(),
            serde_json::to_value(&b.findings).unwrap()
        );
    }

    #[test]
    fn excluded_corpus_licence_refuses_seeds_and_dictionaries() {
        assert!(matches!(
            select_seeds(&[seed("bad", LicenceClass::Excluded)]),
            Err(FuzzPlanError::ExcludedCorpusLicence)
        ));
        assert!(matches!(
            select_dictionary(&[dict("AAA", LicenceClass::Excluded)]),
            Err(FuzzPlanError::ExcludedCorpusLicence)
        ));
        let seeds = select_seeds(&[
            seed("later", LicenceClass::ApproachOnly),
            SeedCorpusEntry {
                name: "early".into(),
                ..seed("early", LicenceClass::AdaptWithAttribution)
            },
        ])
        .unwrap();
        assert_eq!(seeds[0].name, "early");
        assert_eq!(seeds[0].pin_sha, PIN);
        assert_eq!(seeds[0].fetched_at, "2026-02-01T00:00:00Z");
        assert_eq!(seeds[1].licence_class, LicenceClass::ApproachOnly);
        let dictionary =
            select_dictionary(&[dict("\\n", LicenceClass::AdaptWithAttribution)]).unwrap();
        assert_eq!(dictionary[0].pin_sha, OTHER_PIN);
        assert_eq!(dictionary[0].fetched_at, "2026-02-02");
    }

    #[test]
    fn same_crash_set_has_the_same_dedup_buckets() {
        let stack_a = "\
==1423==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x602000000010 at pc 0x0000555555555123\n\
    #0 0x0000555555555123 in parse_length /src/parser.rs:42:7\n\
    #1 0x0000555555555400 in decode (BuildId: a1b2c3d4e5f6789012345678901234567890abcd) /src/decoder.rs:10:3\n";
        let stack_b = "\
==9==ERROR: AddressSanitizer: heap-buffer-overflow on address 0x60200000ffff at pc 0x0000555555559999\n\
    #0 0x0000555555559999 in parse_length /src/parser.rs:42:18\n\
    #1 0x000055555555aaaa in decode (BuildId: ffeeddccbbaa99887766554433221100aabbccdd) /src/decoder.rs:10:1\n";
        let other = "\
    #0 0x1111 in other_fn /src/other.rs:3:1\n";
        let known = bug(
            "oss-fuzz",
            "OSV-2020-1",
            "historical heap overflow in parser `parse_length`",
        );
        let crashes = [
            CrashInput {
                id: "c2".into(),
                sanitizer: SanitizerKind::Address,
                signal: "heap-buffer-overflow".into(),
                stack: stack_b.into(),
            },
            CrashInput {
                id: "c-other".into(),
                sanitizer: SanitizerKind::Address,
                signal: "heap-buffer-overflow".into(),
                stack: other.into(),
            },
            CrashInput {
                id: "c1".into(),
                sanitizer: SanitizerKind::Address,
                signal: "heap-buffer-overflow".into(),
                stack: stack_a.into(),
            },
        ];
        let mut shuffled = crashes.clone();
        shuffled.rotate_left(1);
        let a = dedup_crashes(&crashes, std::slice::from_ref(&known)).unwrap();
        let b = dedup_crashes(&shuffled, &[known]).unwrap();
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            serde_json::to_value(&b).unwrap()
        );
        assert_eq!(a.len(), 2);
        let matched = a.iter().find(|bucket| bucket.crash_ids.len() == 2).unwrap();
        assert_eq!(matched.crash_ids, ["c1", "c2"]);
        assert_eq!(
            matched.normalized_frames,
            [
                "parse_length /src/parser.rs:42",
                "decode /src/decoder.rs:10"
            ]
        );
        assert!(matched.stack_hash.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(matched.stack_hash.len(), 64);
        assert_eq!(matched.matched_bugs.len(), 1);
        assert_eq!(matched.matched_bugs[0].evidence.record_id, "OSV-2020-1");
        assert_eq!(matched.severity, FindingSeverity::Critical);
        assert!(matched.finding_id.is_none());
        let unmatched = a
            .iter()
            .find(|bucket| bucket.crash_ids == ["c-other"])
            .unwrap();
        assert!(unmatched.matched_bugs.is_empty());
    }

    #[test]
    fn harness_skeletons_cover_cargo_fuzz_libfuzzer_and_afl() {
        let ranked = rank_candidates(&[candidate(
            "parse-length",
            "crate::parse_length",
            EntryKind::Parser,
            signals(true, 0, true, false),
            vec![bug("oss-fuzz", "OSV-1", "parser bug in `parse_length`")],
        )])
        .unwrap();
        let harnesses = generate_harnesses(&ranked.findings).unwrap();
        assert_eq!(harnesses.len(), 3);
        assert!(harnesses[0].source.contains("fuzz_target!"));
        assert!(harnesses[0].source.contains("libfuzzer_sys::fuzz_target"));
        assert!(harnesses[1].source.contains("LLVMFuzzerTestOneInput"));
        assert!(harnesses[1].source.contains("crate_parse_length"));
        assert!(harnesses[2].source.contains("afl::fuzz!"));
        assert!(harnesses.iter().all(|h| h.source.contains(REPORT_VERSION)));
        let abstained = rank_candidates(&[candidate(
            "uncited",
            "helper_fn",
            EntryKind::Other,
            signals(true, 0, false, false),
            Vec::new(),
        )])
        .unwrap();
        assert!(generate_harnesses(&abstained.findings).unwrap().is_empty());
    }

    #[test]
    fn sealed_report_emits_shared_findings_round_trips_and_rejects_duplicate_keys() {
        let report = FuzzPlanReport::plan(
            "sample-crate",
            &[candidate(
                "parse-length",
                "parse_length",
                EntryKind::Parser,
                signals(true, 1, true, false),
                vec![bug("oss-fuzz", "OSV-1", "parser bug in `parse_length`")],
            )],
            &[seed("minimal", LicenceClass::AdaptWithAttribution)],
            &[dict(":", LicenceClass::ApproachOnly)],
            &[CrashInput {
                id: "c1".into(),
                sanitizer: SanitizerKind::Address,
                signal: "heap-buffer-overflow".into(),
                stack: "#0 0x10 in parse_length src/parser.rs:42:1\n".into(),
            }],
            &[bug("oss-fuzz", "OSV-1", "parser bug in `parse_length`")],
        )
        .unwrap();
        assert_eq!(report.report_version, REPORT_VERSION);
        assert_eq!(report.seeds[0].pin_sha, PIN);

        // One ranked target and one matched crash bucket, both shared findings.
        let findings = &report.finding_report.findings;
        assert_eq!(findings.len(), 2);
        assert!(findings
            .iter()
            .all(|f| f.scenario == CyberScenario::FuzzPlan && !f.evidence.is_empty()));
        let bucket = &report.crash_buckets[0];
        let crash = findings
            .iter()
            .find(|f| Some(&f.id) == bucket.finding_id.as_ref())
            .unwrap();
        assert!(crash.id.starts_with("crash:"));
        // The bucket and its finding share the one severity type and value.
        assert_eq!(crash.severity, bucket.severity);
        assert_eq!(crash.severity, FindingSeverity::Critical);
        assert_eq!(crash.evidence[0].record_id, "OSV-1");
        assert!(matches!(
            &crash.location,
            FindingLocation::SourceSpan { file, line_start: 42, sink: Some(sink), .. }
                if file == "src/parser.rs" && sink == "parse_length"
        ));
        CyberFindingReport::verify_json(&report.finding_report.to_jcs().unwrap()).unwrap();

        let jcs = report.to_jcs().unwrap();
        let again = FuzzPlanReport::verify_json(&jcs).unwrap();
        assert_eq!(
            again.finding_report.report_sha256,
            report.finding_report.report_sha256
        );
        let text = String::from_utf8(jcs).unwrap();
        let mutated = text.replacen(
            "\"crate_name\":",
            "\"crate_name\":\"sample-crate\",\"crate_name\":",
            1,
        );
        assert!(FuzzPlanReport::verify_json(mutated.as_bytes()).is_err());
    }

    #[test]
    fn tampering_with_detail_or_the_shared_report_is_detected() {
        let report = FuzzPlanReport::plan(
            "sample-crate",
            &[candidate(
                "parse-length",
                "parse_length",
                EntryKind::Parser,
                signals(true, 1, true, false),
                vec![bug("oss-fuzz", "OSV-1", "parser bug in `parse_length`")],
            )],
            &[],
            &[],
            &[CrashInput {
                id: "c1".into(),
                sanitizer: SanitizerKind::Address,
                signal: "heap-buffer-overflow".into(),
                stack: "#0 0x10 in parse_length src/parser.rs:42:1\n".into(),
            }],
            &[bug("oss-fuzz", "OSV-1", "parser bug in `parse_length`")],
        )
        .unwrap();

        let mut severity = report.clone();
        severity.crash_buckets[0].severity = FindingSeverity::Low;
        assert!(matches!(
            severity.verify(),
            Err(FuzzPlanError::InvalidInput(_))
        ));

        let mut sealed = report.clone();
        sealed.finding_report.findings[0].severity = FindingSeverity::Critical;
        assert!(matches!(
            sealed.verify(),
            Err(FuzzPlanError::Finding(FindingError::DigestMismatch))
        ));

        let mut ranking = report.clone();
        ranking.ranking[0].candidate_id = "other".into();
        assert!(ranking.verify().is_err());

        let mut harnesses = report.clone();
        harnesses.harnesses.pop();
        assert!(harnesses.verify().is_err());
    }

    #[test]
    fn approach_only_seeds_and_tokens_contribute_only_hashes_and_provenance() {
        const TOKEN: &str = "APPROACH_ONLY_TOKEN_BYTES_7f3a91";
        const SEED_HASH: &str = "5eed5eed5eed5eed5eed5eed5eed5eed5eed5eed5eed5eed5eed5eed5eed5eed";
        let approach_seed = SeedCorpusEntry {
            content_sha256: SEED_HASH.into(),
            ..seed("approach-only-seed", LicenceClass::ApproachOnly)
        };
        let report = FuzzPlanReport::plan(
            "sample-crate",
            &[candidate(
                "parse-length",
                "parse_length",
                EntryKind::Parser,
                signals(true, 1, true, false),
                vec![bug("oss-fuzz", "OSV-1", "parser bug in `parse_length`")],
            )],
            std::slice::from_ref(&approach_seed),
            &[
                dict(TOKEN, LicenceClass::ApproachOnly),
                dict("ADAPT_TOKEN_OK", LicenceClass::AdaptWithAttribution),
            ],
            &[],
            &[],
        )
        .unwrap();
        let json = String::from_utf8(report.to_jcs().unwrap()).unwrap();

        // The approach-only token's bytes appear nowhere in the report or in
        // any harness skeleton; its hash and provenance do.
        let token_hash = sha256(TOKEN.as_bytes());
        assert!(!json.contains(TOKEN));
        assert!(report.harnesses.iter().all(|h| !h.source.contains(TOKEN)));
        let entry = report
            .dictionary
            .iter()
            .find(|e| e.licence_class == LicenceClass::ApproachOnly)
            .unwrap();
        assert_eq!(entry.token, None);
        assert_eq!(entry.token_sha256, token_hash);
        assert_eq!(entry.corpus, "oss-fuzz");
        assert_eq!(entry.record_id, "dict-1");
        assert_eq!(entry.pin_sha, OTHER_PIN);
        assert_eq!(entry.fetched_at, "2026-02-02");
        assert!(json.contains(&token_hash));

        // A token whose licence allows copying keeps its text; the gate is the licence.
        let adapt = report
            .dictionary
            .iter()
            .find(|e| e.licence_class == LicenceClass::AdaptWithAttribution)
            .unwrap();
        assert_eq!(adapt.token.as_deref(), Some("ADAPT_TOKEN_OK"));

        // The seed is only a hash and provenance: no content field exists, and
        // neither its hash nor its name reaches a harness skeleton.
        let seed_json = serde_json::to_value(&report.seeds[0]).unwrap();
        let mut keys: Vec<_> = seed_json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "content_sha256",
                "corpus",
                "fetched_at",
                "licence_class",
                "name",
                "pin_sha",
                "record_id"
            ]
        );
        assert_eq!(report.seeds[0].content_sha256, SEED_HASH);
        assert!(report
            .harnesses
            .iter()
            .all(|h| !h.source.contains(SEED_HASH) && !h.source.contains(&approach_seed.name)));

        // A tampered report that reproduces an approach-only token is refused.
        let mut leaked = report.clone();
        let entry = leaked
            .dictionary
            .iter_mut()
            .find(|e| e.licence_class == LicenceClass::ApproachOnly)
            .unwrap();
        entry.token = Some(TOKEN.into());
        assert!(matches!(
            leaked.verify(),
            Err(FuzzPlanError::InvalidInput(_))
        ));
    }
}
