//! Byte-exact evidence and conservative answer decisions (#1789, #1786).
//!
//! Hashes establish integrity, not signer identity or semantic entailment.
//! The caller must resolve files from a trusted immutable pin and supply
//! question-specific coverage and an in-domain calibration assessment.

use crate::calibration::{
    default_retrieval_calibration, ece_from_curve, reliability_curve, retrieval_scores_to_p_raw,
    CalibrationPair, IsotonicCalibration, CALIBRATION_BINS,
};
use crate::hub::{Answer, Hit};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const VERSION: &str = "xerj-trace-evidence/v1";
const MAX_SAFE_INTEGER: u64 = (1_u64 << 53) - 1;
const MAX_REPORT_BYTES: usize = 4 * 1024 * 1024;
/// Default calibrated-confidence threshold below which MCP and local-ask
/// evidence receipts abstain and escalate (#1786).
pub const DEFAULT_P_MIN: f64 = 0.8;

#[derive(Debug, thiserror::Error)]
pub enum EvidenceError {
    #[error("invalid evidence: {0}")]
    Invalid(&'static str),
    #[error("evidence JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("pinned source resolution: {0}")]
    Resolution(String),
}

type Result<T> = std::result::Result<T, EvidenceError>;

fn require(ok: bool, reason: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(EvidenceError::Invalid(reason))
    }
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn probability(p: f64) -> bool {
    p.is_finite() && (0.0..=1.0).contains(&p)
}

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn canonical<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    Ok(serde_json_canonicalizer::to_vec(value)?)
}

/// RFC 8785 (JCS) canonical JSON bytes of `value`.
pub fn jcs_canonicalize<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    canonical(value)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedCitation {
    pub corpus: String,
    /// Identifies the repository within a multi-repository corpus.
    pub repository: String,
    pub commit: String,
    pub file: String,
    pub file_sha256: String,
    pub byte_start: u64,
    /// Exclusive; offsets refer to original bytes, never rendered text.
    pub byte_end: u64,
    pub line_start: u64,
    pub line_end: u64,
    pub span_sha256: String,
}

impl PinnedCitation {
    pub fn from_bytes(
        corpus: String,
        repository: String,
        commit: String,
        file: String,
        bytes: &[u8],
        span: std::ops::Range<usize>,
    ) -> Result<Self> {
        require(
            span.start < span.end && span.end <= bytes.len(),
            "byte range",
        )?;
        let line = |end| 1 + bytes[..end].iter().filter(|&&b| b == b'\n').count() as u64;
        let citation = Self {
            corpus,
            repository,
            commit,
            file,
            file_sha256: sha256(bytes),
            byte_start: span.start as u64,
            byte_end: span.end as u64,
            line_start: line(span.start),
            line_end: line(span.end - 1),
            span_sha256: sha256(&bytes[span]),
        };
        citation.validate()?;
        Ok(citation)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        require(
            !self.corpus.trim().is_empty() && !self.repository.trim().is_empty(),
            "source identity",
        )?;
        require(hex(&self.commit, 40), "full lowercase git commit required")?;
        require(
            !self.file.is_empty()
                && !self.file.contains(['\\', ':', '\0'])
                && self
                    .file
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != ".."),
            "relative source path",
        )?;
        require(
            hex(&self.file_sha256, 64) && hex(&self.span_sha256, 64),
            "lowercase SHA-256 required",
        )?;
        require(
            self.byte_start < self.byte_end
                && self.byte_end <= MAX_SAFE_INTEGER
                && self.line_start > 0
                && self.line_start <= self.line_end
                && self.line_end <= MAX_SAFE_INTEGER,
            "citation bounds",
        )
    }

    pub fn verify_bytes(&self, bytes: &[u8]) -> Result<()> {
        self.validate()?;
        require(sha256(bytes) == self.file_sha256, "file digest mismatch")?;
        let start = usize::try_from(self.byte_start)
            .map_err(|_| EvidenceError::Invalid("offset overflow"))?;
        let end = usize::try_from(self.byte_end)
            .map_err(|_| EvidenceError::Invalid("offset overflow"))?;
        require(end <= bytes.len(), "byte range beyond source")?;
        let rebuilt = Self::from_bytes(
            self.corpus.clone(),
            self.repository.clone(),
            self.commit.clone(),
            self.file.clone(),
            bytes,
            start..end,
        )?;
        require(
            self.span_sha256 == rebuilt.span_sha256
                && self.line_start == rebuilt.line_start
                && self.line_end == rebuilt.line_end,
            "span digest or line mismatch",
        )
    }

    /// Exact `[byte_start, byte_end]` byte span in the pinned file.
    pub fn byte_span(&self) -> [u64; 2] {
        [self.byte_start, self.byte_end]
    }

    /// Resolve a 1-based line number (and optional exact UTF-8 excerpt starting
    /// on that line) in `bytes` into a byte-exact [`PinnedCitation`] with
    /// `file_sha256` and `span_sha256` (#1789).
    ///
    /// When `excerpt` is `Some(ex)` and non-empty, `ex` must appear verbatim
    /// starting on `line` (indentation on that line is allowed; newline
    /// normalization and searching other lines are not). When `excerpt` is
    /// `None` (or empty), the full line bytes are pinned (excluding the
    /// trailing `\n` unless the line is empty).
    pub fn from_file_line(
        corpus: String,
        repository: String,
        commit: String,
        file: String,
        bytes: &[u8],
        line: u64,
        excerpt: Option<&str>,
    ) -> Result<Self> {
        require(line > 0, "line number must be >= 1")?;
        let line_idx = usize::try_from(line - 1)
            .map_err(|_| EvidenceError::Invalid("line number overflow"))?;
        let line_start = if line_idx == 0 {
            0
        } else {
            bytes
                .iter()
                .enumerate()
                .filter(|&(_, &b)| b == b'\n')
                .nth(line_idx - 1)
                .map(|(i, _)| i + 1)
                .ok_or(EvidenceError::Invalid("line beyond source"))?
        };
        require(line_start < bytes.len(), "line beyond source")?;
        let (byte_start, byte_end) = match excerpt.filter(|ex| !ex.is_empty()) {
            Some(ex) => {
                let text = std::str::from_utf8(bytes)
                    .map_err(|_| EvidenceError::Invalid("source is not UTF-8"))?;
                let offset = text[line_start..]
                    .find(ex)
                    .filter(|&off| !text[line_start..line_start + off].contains('\n'))
                    .ok_or(EvidenceError::Invalid("excerpt does not match source line"))?;
                let start = line_start + offset;
                (start, start + ex.len())
            }
            None => {
                let next_nl = bytes[line_start..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|p| line_start + p);
                let end = match next_nl {
                    Some(nl) if nl > line_start => nl,
                    Some(nl) => nl + 1, // empty line: pin the newline byte so start < end
                    None => bytes.len(),
                };
                (line_start, end)
            }
        };
        Self::from_bytes(
            corpus,
            repository,
            commit,
            file,
            bytes,
            byte_start..byte_end,
        )
    }
}

/// Whether a local corpus pin came from a git HEAD commit or from a fallback
/// catalog run digest (#1789).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorpusPinKind {
    GitCommit,
    CatalogDigest,
}

/// Immutable pin resolved for a local indexed folder or repository (#1789).
///
/// `pin` is always 40 lowercase hex characters so it can be embedded directly
/// in [`PinnedCitation::commit`] and verified by `xerj trace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusPin {
    pub kind: CorpusPinKind,
    pub pin: String,
    pub repository: String,
}

fn find_git_dirs(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut cur = Some(dir);
    for _ in 0..64 {
        let here = cur?;
        let dot_git = here.join(".git");
        let git_dir = if dot_git.is_dir() {
            Some(dot_git)
        } else if dot_git.is_file() {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let target = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
            let target = Path::new(target);
            Some(if target.is_absolute() {
                target.to_path_buf()
            } else {
                here.join(target)
            })
        } else {
            None
        };
        if let Some(git_dir) = git_dir {
            let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
                .ok()
                .map(|c| {
                    let c = Path::new(c.trim());
                    if c.is_absolute() {
                        c.to_path_buf()
                    } else {
                        git_dir.join(c)
                    }
                })
                .unwrap_or_else(|| git_dir.clone());
            return Some((git_dir, common_dir));
        }
        cur = here.parent();
    }
    None
}

fn git_head_sha40(dir: &Path) -> Option<String> {
    let (git_dir, common_dir) = find_git_dirs(dir)?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    let lower = |s: &str| {
        let s = s.trim().to_ascii_lowercase();
        hex(&s, 40).then_some(s)
    };
    if let Some(sha) = lower(head) {
        return Some(sha);
    }
    let name = head.strip_prefix("ref:")?.trim();
    if name.contains("..") {
        return None;
    }
    for base in [&git_dir, &common_dir] {
        if let Ok(text) = std::fs::read_to_string(base.join(name)) {
            if let Some(sha) = lower(&text) {
                return Some(sha);
            }
        }
    }
    let packed = std::fs::read_to_string(common_dir.join("packed-refs")).ok()?;
    packed.lines().find_map(|line| {
        let (sha, refname) = line.split_once(' ')?;
        (refname.trim() == name).then(|| lower(sha)).flatten()
    })
}

/// Resolve the version pin for a local root directory: its git HEAD commit SHA
/// when inside a git repository, or a deterministic 40-hex catalog run digest
/// otherwise (#1789).
pub fn resolve_corpus_pin(root: &Path, catalog_run_id: Option<&str>) -> CorpusPin {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let repository = canonical
        .file_name()
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_string());
    if let Some(sha) = git_head_sha40(&canonical) {
        return CorpusPin {
            kind: CorpusPinKind::GitCommit,
            pin: sha,
            repository,
        };
    }
    let seed = catalog_run_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| canonical.to_string_lossy().into_owned());
    let digest = sha256(seed.as_bytes());
    CorpusPin {
        kind: CorpusPinKind::CatalogDigest,
        pin: digest[..40].to_string(),
        repository,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Confidence {
    pub calibration_sha256: String,
    pub domain: String,
    pub p_raw: f64,
    pub p_cal: f64,
    pub ece: f64,
    pub heldout_n: u64,
    pub reliability: Vec<ConfidenceBin>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfidenceBin {
    pub lo: f64,
    pub hi: f64,
    pub n: u64,
    pub mean_p: f64,
    pub positive_rate: f64,
}

impl Confidence {
    /// Held-out observations must not have been used to fit this model.
    /// `domain` names the scorer and task, not merely a corpus slug.
    pub fn isotonic(
        p_raw: f64,
        domain: String,
        model: &IsotonicCalibration,
        heldout: &[CalibrationPair],
    ) -> Result<Self> {
        require(probability(p_raw), "raw probability")?;
        let knots = model.knots();
        require(
            !domain.trim().is_empty()
                && !knots.is_empty()
                && !heldout.is_empty()
                && knots.iter().all(|&(p, y)| probability(p) && probability(y))
                && heldout.iter().all(|p| probability(p.p) && probability(p.y)),
            "missing or invalid calibration assessment",
        )?;
        let pairs: Vec<_> = heldout
            .iter()
            .map(|p| CalibrationPair {
                p: model.apply(p.p),
                y: p.y,
            })
            .collect();
        let curve = reliability_curve(&pairs, CALIBRATION_BINS);
        let observations: Vec<_> = heldout.iter().map(|p| (p.p, p.y)).collect();
        let result = Self {
            calibration_sha256: sha256(&canonical(&(&domain, &knots, &observations))?),
            domain,
            p_raw,
            p_cal: model.apply(p_raw),
            ece: ece_from_curve(&curve),
            heldout_n: heldout.len() as u64,
            reliability: curve
                .iter()
                .map(|b| ConfidenceBin {
                    lo: b.lo,
                    hi: b.hi,
                    n: b.n as u64,
                    mean_p: b.mean_p,
                    positive_rate: b.positive_rate,
                })
                .collect(),
        };
        result.validate()?;
        Ok(result)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        require(
            hex(&self.calibration_sha256, 64)
                && !self.domain.trim().is_empty()
                && probability(self.p_raw)
                && probability(self.p_cal)
                && probability(self.ece)
                && self.heldout_n > 0
                && self.heldout_n <= MAX_SAFE_INTEGER
                && !self.reliability.is_empty()
                && self.reliability.len() <= CALIBRATION_BINS,
            "confidence metadata",
        )?;
        let mut total = 0_u64;
        let mut weighted_error = 0.0;
        let mut previous_hi = 0.0;
        for b in &self.reliability {
            require(
                probability(b.lo)
                    && probability(b.hi)
                    && b.lo < b.hi
                    && b.lo >= previous_hi
                    && probability(b.mean_p)
                    && b.mean_p + 1e-12 >= b.lo
                    && b.mean_p <= b.hi + 1e-12
                    && probability(b.positive_rate)
                    && b.n > 0
                    && b.n <= self.heldout_n,
                "reliability bin",
            )?;
            total = total
                .checked_add(b.n)
                .ok_or(EvidenceError::Invalid("bin count overflow"))?;
            weighted_error += b.n as f64 * (b.positive_rate - b.mean_p).abs();
            previous_hi = b.hi;
        }
        require(
            total == self.heldout_n && (weighted_error / total as f64 - self.ece).abs() <= 1e-12,
            "reliability count or ECE mismatch",
        )
    }
}

/// Compute a validated, in-domain calibrated [`Confidence`] for raw retrieval
/// scores (highest first) using the default PAVA isotonic calibrator fitted on
/// the verified FiQA retrieval baseline (`calibration::default_retrieval_calibration`,
/// #1786).
///
/// The calibration curve metadata (`calibration_sha256`, `ece`, `heldout_n`,
/// `reliability`) is computed once per process and reused across calls, yielding
/// bit-identical results to calling [`Confidence::isotonic`] per query.
pub fn calibrated_retrieval_confidence(scores: &[f64]) -> Confidence {
    static BASE: std::sync::OnceLock<Confidence> = std::sync::OnceLock::new();
    let model = default_retrieval_calibration();
    let template = BASE.get_or_init(|| {
        Confidence::isotonic(0.5, model.domain.clone(), &model.isotonic, &model.heldout)
            .expect("default retrieval calibration model is valid")
    });
    let p_raw = retrieval_scores_to_p_raw(scores);
    let mut conf = template.clone();
    conf.p_raw = p_raw;
    conf.p_cal = model.isotonic.apply(p_raw);
    conf
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub id: String,
    pub text: String,
    pub evidence_indices: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceEntry {
    pub tool_call_id: String,
    pub question: String,
    /// Exact text returned to the caller; not re-rendered during audit.
    pub shown_answer: String,
    pub claims: Vec<Claim>,
    pub citations: Vec<PinnedCitation>,
    pub confidence: Option<Confidence>,
    pub p_min: f64,
    /// Question-specific gaps supplied by the coverage evaluator.
    pub coverage_gaps: Vec<String>,
    pub abstain: bool,
    pub escalate: bool,
    /// Concise summary of why the entry abstained and escalated (omitted when
    /// not populated so legacy receipts preserve bit-identical JCS digests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abstain_reason: Option<String>,
}

impl TraceEntry {
    fn gaps(&self) -> Vec<String> {
        let mut gaps = self.coverage_gaps.clone();
        if self.citations.is_empty() {
            gaps.push("no byte-exact pinned evidence".into());
        }
        if self.claims.is_empty() || self.claims.iter().any(|c| c.evidence_indices.is_empty()) {
            gaps.push("claim has no evidence binding".into());
        }
        match &self.confidence {
            None => gaps.push("no in-domain calibration assessment".into()),
            Some(c) if c.p_cal < self.p_min => {
                gaps.push("calibrated confidence below threshold".into());
            }
            Some(_) => {}
        }
        gaps
    }

    pub fn finalize(mut self) -> Result<Self> {
        let abstain = !self.gaps().is_empty();
        self.abstain = abstain;
        self.escalate = abstain;
        self.validate()?;
        Ok(self)
    }

    /// Finalize the entry and populate [`TraceEntry::abstain_reason`] when
    /// abstaining (#1786).
    pub fn finalize_with_reason(mut self) -> Result<Self> {
        let gaps = self.gaps();
        let abstain = !gaps.is_empty();
        self.abstain = abstain;
        self.escalate = abstain;
        self.abstain_reason = if abstain { Some(gaps.join("; ")) } else { None };
        self.validate()?;
        Ok(self)
    }

    pub fn abstain_gaps(&self) -> Vec<String> {
        self.gaps()
    }

    fn validate(&self) -> Result<()> {
        require(
            !self.tool_call_id.trim().is_empty()
                && !self.question.trim().is_empty()
                && probability(self.p_min)
                && self.coverage_gaps.iter().all(|g| !g.trim().is_empty()),
            "entry metadata",
        )?;
        if let Some(reason) = &self.abstain_reason {
            require(
                self.abstain && !reason.trim().is_empty(),
                "abstain_reason requires abstention",
            )?;
        }
        if let Some(c) = &self.confidence {
            c.validate()?;
        }
        for citation in &self.citations {
            citation.validate()?;
        }
        let mut ids = HashSet::new();
        for c in &self.claims {
            require(
                !c.id.trim().is_empty() && ids.insert(&c.id) && !c.text.trim().is_empty(),
                "claim identity",
            )?;
            let mut indices = HashSet::new();
            for &i in &c.evidence_indices {
                require(
                    (i as usize) < self.citations.len() && indices.insert(i),
                    "claim evidence reference",
                )?;
            }
        }
        let must_abstain = !self.gaps().is_empty();
        require(
            self.abstain == must_abstain && self.escalate == must_abstain,
            "decision must fail closed",
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceEvidenceReport {
    pub report_version: String,
    pub session_id: String,
    pub entries: Vec<TraceEntry>,
    pub evidence_receipt_sha256: String,
}

#[derive(Serialize)]
struct ReportPayload<'a> {
    report_version: &'a str,
    session_id: &'a str,
    entries: &'a [TraceEntry],
}

impl TraceEvidenceReport {
    /// The digest is not part of its own pre-image.
    fn digest(&self) -> Result<String> {
        Ok(sha256(&canonical(&ReportPayload {
            report_version: &self.report_version,
            session_id: &self.session_id,
            entries: &self.entries,
        })?))
    }

    fn validate(&self) -> Result<()> {
        require(
            self.report_version == VERSION
                && !self.session_id.trim().is_empty()
                && !self.entries.is_empty(),
            "report metadata",
        )?;
        let mut calls = HashSet::new();
        for e in &self.entries {
            require(calls.insert(&e.tool_call_id), "duplicate tool call")?;
            e.validate()?;
        }
        Ok(())
    }

    pub fn new(session_id: String, entries: Vec<TraceEntry>) -> Result<Self> {
        let mut report = Self {
            report_version: VERSION.into(),
            session_id,
            entries,
            evidence_receipt_sha256: String::new(),
        };
        report.validate()?;
        report.evidence_receipt_sha256 = report.digest()?;
        require(
            canonical(&report)?.len() <= MAX_REPORT_BYTES,
            "report byte limit",
        )?;
        Ok(report)
    }

    pub fn to_jcs(&self) -> Result<Vec<u8>> {
        self.validate()?;
        require(
            self.evidence_receipt_sha256 == self.digest()?,
            "report digest mismatch",
        )?;
        let bytes = canonical(self)?;
        require(bytes.len() <= MAX_REPORT_BYTES, "report byte limit")?;
        Ok(bytes)
    }

    /// Parse directly into typed structs: duplicate fields, unknown members,
    /// invalid UTF-16, bool-as-integer, and excessive JSON nesting are errors.
    /// The resolver MUST use (repository, commit, file), never mutable HEAD.
    pub fn verify(
        json: &[u8],
        mut resolve: impl FnMut(&PinnedCitation) -> Result<Vec<u8>>,
    ) -> Result<Self> {
        require(json.len() <= MAX_REPORT_BYTES, "report byte limit")?;
        let report: Self = serde_json::from_slice(json)?;
        report.to_jcs()?;
        for entry in &report.entries {
            for citation in &entry.citations {
                citation.verify_bytes(&resolve(citation)?)?;
            }
        }
        Ok(report)
    }
}

/// Original file bytes resolved by a trusted caller at `Answer::pin_sha`.
/// Never populate this from rendered snippets or a mutable working tree.
pub struct PinnedSource {
    pub repository: String,
    pub bytes: Vec<u8>,
}

/// Caller-owned invocation identity, exact displayed text and coverage assessment.
/// Search scores are not calibrated probabilities. Missing calibration fails closed.
pub struct AnswerEvidence {
    pub session_id: String,
    pub tool_call_id: String,
    pub question: String,
    pub shown_answer: String,
    pub confidence: Option<Confidence>,
    pub p_min: f64,
    /// An empty list asserts that the caller assessed question-specific coverage.
    pub coverage_gaps: Vec<String>,
}

impl Hit {
    /// Pin only an exact UTF-8 excerpt on the hit's declared, one-based line.
    /// Indentation is allowed; newline normalization and searching other lines are not.
    pub fn pinned_citation(
        &self,
        corpus: &str,
        commit: &str,
        source: &PinnedSource,
    ) -> Result<PinnedCitation> {
        require(
            self.line > 0 && !self.text.is_empty(),
            "hit has no exact excerpt",
        )?;
        let text = std::str::from_utf8(&source.bytes)
            .map_err(|_| EvidenceError::Invalid("source is not UTF-8"))?;
        let start = if self.line == 1 {
            0
        } else {
            text.match_indices('\n')
                .nth(self.line as usize - 2)
                .map(|(i, _)| i + 1)
                .ok_or(EvidenceError::Invalid("hit line beyond source"))?
        };
        let offset = text[start..]
            .find(&self.text)
            .filter(|&offset| !text[start..start + offset].contains('\n'))
            .ok_or(EvidenceError::Invalid(
                "hit excerpt does not match source line",
            ))?;
        let byte_start = start + offset;
        PinnedCitation::from_bytes(
            corpus.into(),
            source.repository.clone(),
            commit.into(),
            self.file.clone(),
            &source.bytes,
            byte_start..byte_start + self.text.len(),
        )
    }
}

impl Answer {
    /// Build a separate receipt without changing any legacy answer or hit fields.
    ///
    /// `resolve` must select the original file using this answer's corpus and
    /// immutable pin plus the hit's file, not HEAD. `None` means unavailable;
    /// resolution/integrity errors are returned, never silently downgraded.
    /// Claims record retrieved excerpts, not inferred semantic entailment.
    pub fn evidence_report(
        &self,
        context: AnswerEvidence,
        mut resolve: impl FnMut(&Hit) -> Result<Option<PinnedSource>>,
    ) -> Result<TraceEvidenceReport> {
        let mut entry = TraceEntry {
            tool_call_id: context.tool_call_id,
            question: context.question,
            shown_answer: context.shown_answer,
            claims: Vec::new(),
            citations: Vec::new(),
            confidence: context.confidence,
            p_min: context.p_min,
            coverage_gaps: context.coverage_gaps,
            abstain: true,
            escalate: true,
            abstain_reason: None,
        };
        if self.truncated {
            entry.coverage_gaps.push("answer was truncated".into());
        }
        for (i, hit) in self.hits.iter().enumerate() {
            if hit.text.trim().is_empty() {
                entry.coverage_gaps.push(format!("hit {i} has no excerpt"));
                continue;
            }
            let mut evidence_indices = Vec::new();
            if let Some(source) = resolve(hit)? {
                let citation = hit.pinned_citation(&self.corpus, &self.pin_sha, &source)?;
                evidence_indices.push(
                    u32::try_from(entry.citations.len())
                        .map_err(|_| EvidenceError::Invalid("too many citations"))?,
                );
                entry.citations.push(citation);
            } else {
                entry
                    .coverage_gaps
                    .push(format!("hit {i}: pinned source unavailable"));
            }
            if hit.value.is_some() {
                entry
                    .coverage_gaps
                    .push(format!("hit {i}: separate value not assessed"));
            }
            entry.claims.push(Claim {
                id: format!("hit-{i}"),
                text: hit.text.clone(),
                evidence_indices,
            });
        }
        TraceEvidenceReport::new(context.session_id, vec![entry.finalize()?])
    }

    /// Build a calibrated evidence receipt (#1786): fills in the default
    /// in-domain PAVA isotonic retrieval [`Confidence`] when `context.confidence`
    /// is `None`, and populates `abstain_reason` when abstaining.
    pub fn calibrated_evidence_report(
        &self,
        mut context: AnswerEvidence,
        mut resolve: impl FnMut(&Hit) -> Result<Option<PinnedSource>>,
    ) -> Result<TraceEvidenceReport> {
        if context.confidence.is_none() {
            let scores: Vec<f64> = self.hits.iter().map(|h| f64::from(h.score)).collect();
            context.confidence = Some(calibrated_retrieval_confidence(&scores));
        }
        let mut entry = TraceEntry {
            tool_call_id: context.tool_call_id,
            question: context.question,
            shown_answer: context.shown_answer,
            claims: Vec::new(),
            citations: Vec::new(),
            confidence: context.confidence,
            p_min: context.p_min,
            coverage_gaps: context.coverage_gaps,
            abstain: true,
            escalate: true,
            abstain_reason: None,
        };
        if self.truncated {
            entry.coverage_gaps.push("answer was truncated".into());
        }
        if self.hits.is_empty() {
            entry.coverage_gaps.push("no hits returned".into());
        }
        for (i, hit) in self.hits.iter().enumerate() {
            if hit.text.trim().is_empty() {
                entry.coverage_gaps.push(format!("hit {i} has no excerpt"));
                continue;
            }
            let mut evidence_indices = Vec::new();
            if let Some(source) = resolve(hit)? {
                let citation = hit.pinned_citation(&self.corpus, &self.pin_sha, &source)?;
                evidence_indices.push(
                    u32::try_from(entry.citations.len())
                        .map_err(|_| EvidenceError::Invalid("too many citations"))?,
                );
                entry.citations.push(citation);
            } else {
                entry
                    .coverage_gaps
                    .push(format!("hit {i}: pinned source unavailable"));
            }
            if hit.value.is_some() {
                entry
                    .coverage_gaps
                    .push(format!("hit {i}: separate value not assessed"));
            }
            entry.claims.push(Claim {
                id: format!("hit-{i}"),
                text: hit.text.clone(),
                evidence_indices,
            });
        }
        TraceEvidenceReport::new(context.session_id, vec![entry.finalize_with_reason()?])
    }
}

/// One local-node search or definition hit to bind into a version-pinned
/// evidence receipt (#1789, #1786).
#[derive(Debug, Clone)]
pub struct LocalHitRef {
    pub file: String,
    pub line: u64,
    pub excerpt: String,
    pub score: f64,
}

/// Build a calibrated, version-pinned [`TraceEvidenceReport`] for local-node
/// `xerj search` / `xerj def` hits (#1789, #1786).
///
/// `resolve` reads the original file bytes for a hit relative to the pinned
/// corpus root (or git commit). When a file cannot be resolved or the excerpt
/// does not match the declared line, that gap is recorded and the receipt
/// abstains rather than fabricating a byte span.
pub fn local_evidence_report(
    corpus: &str,
    pin: &CorpusPin,
    hits: &[LocalHitRef],
    mut context: AnswerEvidence,
    mut resolve: impl FnMut(&LocalHitRef) -> Result<Option<Vec<u8>>>,
) -> Result<TraceEvidenceReport> {
    if context.confidence.is_none() {
        let scores: Vec<f64> = hits.iter().map(|h| h.score).collect();
        context.confidence = Some(calibrated_retrieval_confidence(&scores));
    }
    let mut entry = TraceEntry {
        tool_call_id: context.tool_call_id,
        question: context.question,
        shown_answer: context.shown_answer,
        claims: Vec::new(),
        citations: Vec::new(),
        confidence: context.confidence,
        p_min: context.p_min,
        coverage_gaps: context.coverage_gaps,
        abstain: true,
        escalate: true,
        abstain_reason: None,
    };
    if hits.is_empty() {
        entry.coverage_gaps.push("no hits returned".into());
    }
    for (i, hit) in hits.iter().enumerate() {
        if hit.excerpt.trim().is_empty() {
            entry.coverage_gaps.push(format!("hit {i} has no excerpt"));
            continue;
        }
        let mut evidence_indices = Vec::new();
        if hit.line == 0 || hit.file.trim().is_empty() {
            entry
                .coverage_gaps
                .push(format!("hit {i}: missing file or line locator"));
        } else if let Some(bytes) = resolve(hit)? {
            let trimmed_first = hit.excerpt.lines().next().unwrap_or(&hit.excerpt).trim();
            let citation = PinnedCitation::from_file_line(
                corpus.into(),
                pin.repository.clone(),
                pin.pin.clone(),
                hit.file.clone(),
                &bytes,
                hit.line,
                Some(hit.excerpt.as_str()),
            )
            .or_else(|_| {
                PinnedCitation::from_file_line(
                    corpus.into(),
                    pin.repository.clone(),
                    pin.pin.clone(),
                    hit.file.clone(),
                    &bytes,
                    hit.line,
                    (!trimmed_first.is_empty()).then_some(trimmed_first),
                )
            })
            .or_else(|_| {
                PinnedCitation::from_file_line(
                    corpus.into(),
                    pin.repository.clone(),
                    pin.pin.clone(),
                    hit.file.clone(),
                    &bytes,
                    hit.line,
                    None,
                )
            });
            match citation {
                Ok(c) => {
                    evidence_indices.push(
                        u32::try_from(entry.citations.len())
                            .map_err(|_| EvidenceError::Invalid("too many citations"))?,
                    );
                    entry.citations.push(c);
                }
                Err(e) => {
                    entry
                        .coverage_gaps
                        .push(format!("hit {i}: could not pin bytes ({e})"));
                }
            }
        } else {
            entry
                .coverage_gaps
                .push(format!("hit {i}: pinned source unavailable"));
        }
        entry.claims.push(Claim {
            id: format!("hit-{i}"),
            text: hit.excerpt.clone(),
            evidence_indices,
        });
    }
    TraceEvidenceReport::new(context.session_id, vec![entry.finalize_with_reason()?])
}

#[cfg(test)]
mod tests {
    use super::*;

    // CRLF and UTF-8 deliberately remain unnormalized.
    const FILE: &[u8] = b"first\r\nsecond \xc3\xa9\r\nthird\n";

    fn citation() -> PinnedCitation {
        PinnedCitation::from_bytes(
            "sample".into(),
            "owner/repo".into(),
            "a".repeat(40),
            "src/example.txt".into(),
            FILE,
            7..18,
        )
        .unwrap()
    }

    fn confidence() -> Confidence {
        let train = [
            CalibrationPair::new(0.1, false),
            CalibrationPair::new(0.9, true),
        ];
        let heldout = [
            CalibrationPair::new(0.05, false),
            CalibrationPair::new(0.95, true),
        ];
        Confidence::isotonic(
            0.95,
            "fixture-answer-support/v1".into(),
            &IsotonicCalibration::fit(&train),
            &heldout,
        )
        .unwrap()
    }

    fn entry() -> TraceEntry {
        TraceEntry {
            tool_call_id: "call-1".into(),
            question: "What is on line two?".into(),
            shown_answer: "second \u{e9}\r\n".into(),
            claims: vec![Claim {
                id: "claim-1".into(),
                text: "Line two contains second followed by an accented e.".into(),
                evidence_indices: vec![0],
            }],
            citations: vec![citation()],
            confidence: Some(confidence()),
            p_min: 0.8,
            coverage_gaps: vec![],
            abstain: false,
            escalate: false,
            abstain_reason: None,
        }
        .finalize()
        .unwrap()
    }

    fn report() -> TraceEvidenceReport {
        TraceEvidenceReport::new("session-1".into(), vec![entry()]).unwrap()
    }

    fn answer() -> Answer {
        use crate::hub::{AnswerMode, AnsweredFrom, LicenceClass};
        Answer {
            corpus: "sample".into(),
            pin_sha: "a".repeat(40),
            pin_date: "2026-11-04".into(),
            age_days: 0,
            licence_spdx: "MIT".into(),
            licence_class: LicenceClass::AdaptWithAttribution,
            answered_from: AnsweredFrom::LocalPack,
            mode: AnswerMode::How,
            hits: vec![Hit {
                file: "src/example.txt".into(),
                line: 2,
                kind: "passage".into(),
                text: "second é\r\n".into(),
                value: None,
                score: 100.0,
                licence_warning: None,
            }],
            truncated: false,
            warnings: vec![],
        }
    }

    fn answer_context(a: &Answer) -> AnswerEvidence {
        AnswerEvidence {
            session_id: "session-1".into(),
            tool_call_id: "call-1".into(),
            question: "What is on line two?".into(),
            shown_answer: crate::hub::render(a),
            confidence: Some(confidence()),
            p_min: 0.8,
            coverage_gaps: vec![],
        }
    }

    fn source() -> PinnedSource {
        PinnedSource {
            repository: "owner/repo".into(),
            bytes: FILE.to_vec(),
        }
    }

    #[test]
    fn answer_bridge_pins_utf8_crlf_and_preserves_wire_fields() {
        let a = answer();
        let before = serde_json::to_value(&a).unwrap();
        let r = a
            .evidence_report(answer_context(&a), |_| Ok(Some(source())))
            .unwrap();
        let e = &r.entries[0];
        assert!(!e.abstain && !e.escalate);
        assert_eq!(e.shown_answer, crate::hub::render(&a));
        assert_eq!(e.claims[0].evidence_indices, vec![0]);
        let c = &e.citations[0];
        assert_eq!((c.byte_start, c.byte_end), (7, 18));
        assert_eq!(c.span_sha256, sha256("second é\r\n".as_bytes()));
        c.verify_bytes(FILE).unwrap();
        let jcs = r.to_jcs().unwrap();
        assert_eq!(jcs, canonical(&r).unwrap());
        TraceEvidenceReport::verify(&jcs, |_| Ok(FILE.to_vec())).unwrap();
        assert_eq!(serde_json::to_value(&a).unwrap(), before);
        assert_eq!(before.as_object().unwrap().len(), 11);
        assert_eq!(before["hits"][0].as_object().unwrap().len(), 7);
        let round_trip: Answer = serde_json::from_value(before.clone()).unwrap();
        assert_eq!(serde_json::to_value(round_trip).unwrap(), before);
    }

    #[test]
    fn answer_bridge_abstains_for_missing_hits_sources_and_calibration() {
        for case in 0..6 {
            let mut a = answer();
            let mut context = answer_context(&a);
            match case {
                0 => a.hits.clear(),
                1 => context.confidence.as_mut().unwrap().p_cal = 0.2,
                2 => context.confidence = None,
                3 => context.coverage_gaps.push("question not covered".into()),
                4 => a.truncated = true,
                _ => {}
            }
            let r = a
                .evidence_report(context, |_| {
                    Ok(if case == 5 { None } else { Some(source()) })
                })
                .unwrap();
            assert!(r.entries[0].abstain && r.entries[0].escalate, "case {case}");
            r.to_jcs().unwrap();
        }
    }

    #[test]
    fn answer_bridge_rejects_wrong_lines_rendered_text_and_resolution_errors() {
        let mut a = answer();
        for line in [0, 1, 3, 10] {
            a.hits[0].line = line;
            assert!(a
                .evidence_report(answer_context(&a), |_| Ok(Some(source())))
                .is_err());
        }
        a.hits[0].line = 2;
        a.hits[0].text = "second é\n".into();
        assert!(a
            .evidence_report(answer_context(&a), |_| Ok(Some(source())))
            .is_err());
        assert!(a
            .evidence_report(answer_context(&a), |_| {
                Err(EvidenceError::Resolution("pin unavailable".into()))
            })
            .is_err());
    }

    #[test]
    fn exact_bytes_lines_and_round_trip() {
        let c = citation();
        assert_eq!((c.line_start, c.line_end), (2, 2));
        assert_eq!(&FILE[7..18], b"second \xc3\xa9\r\n");
        c.verify_bytes(FILE).unwrap();
        let r = report();
        let sample_hex: String = r
            .to_jcs()
            .unwrap()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        println!("SAMPLE_REPORT_HEX={sample_hex}");
        let verified = TraceEvidenceReport::verify(&r.to_jcs().unwrap(), |pin| {
            assert_eq!(pin.commit, "a".repeat(40));
            Ok(FILE.to_vec())
        })
        .unwrap();
        assert!(!verified.entries[0].abstain);
        assert_eq!(verified.entries[0].confidence.as_ref().unwrap().ece, 0.0);
    }

    #[test]
    fn modified_file_span_lines_and_report_are_rejected() {
        assert!(citation().verify_bytes(b"first\nsecond\nthird\n").is_err());
        let mut c = citation();
        c.line_end += 1;
        assert!(c.verify_bytes(FILE).is_err());
        let mut c = citation();
        c.span_sha256 = "0".repeat(64);
        assert!(c.verify_bytes(FILE).is_err());
        let mut r = report();
        r.entries[0].shown_answer.push('!');
        assert!(r.to_jcs().is_err());
    }

    #[test]
    fn gap_abstains_even_with_high_calibrated_confidence() {
        let mut e = entry();
        e.coverage_gaps = vec!["source does not cover the related service".into()];
        let e = e.finalize().unwrap();
        assert_eq!(e.confidence.as_ref().unwrap().p_cal, 1.0);
        assert!(e.abstain && e.escalate);
        assert!(e.abstain_gaps()[0].contains("related service"));
    }

    #[test]
    fn no_calibration_no_evidence_or_low_confidence_abstains() {
        let mut e = entry();
        e.confidence = None;
        assert!(e.finalize().unwrap().abstain);
        let mut e = entry();
        e.claims[0].evidence_indices.clear();
        e.citations.clear();
        assert!(e.finalize().unwrap().abstain);
        let mut e = entry();
        e.confidence.as_mut().unwrap().p_cal = 0.79;
        assert!(e.finalize().unwrap().abstain);
        let mut e = entry();
        e.confidence.as_mut().unwrap().p_cal = 0.8;
        assert!(!e.finalize().unwrap().abstain);
    }

    #[test]
    fn invalid_references_and_confidence_fail_instead_of_clamping() {
        let mut e = entry();
        e.claims[0].evidence_indices = vec![99];
        assert!(e.finalize().is_err());
        let mut e = entry();
        e.confidence.as_mut().unwrap().p_cal = f64::NAN;
        assert!(e.finalize().is_err());
        let mut e = entry();
        e.confidence.as_mut().unwrap().ece = 0.4;
        assert!(e.finalize().is_err());
        assert!(
            Confidence::isotonic(0.9, "domain".into(), &IsotonicCalibration::fit(&[]), &[])
                .is_err()
        );
    }

    #[test]
    fn floating_point_bin_boundary_is_a_valid_assessment() {
        let train: Vec<_> = (0..10).map(|i| CalibrationPair::new(0.5, i == 0)).collect();
        let heldout = vec![CalibrationPair::new(0.5, false); 6];
        Confidence::isotonic(
            0.5,
            "boundary-fixture/v1".into(),
            &IsotonicCalibration::fit(&train),
            &heldout,
        )
        .unwrap();
    }

    #[test]
    fn strict_json_and_safe_integer_bounds() {
        let json = String::from_utf8(report().to_jcs().unwrap()).unwrap();
        for bad in [
            json.replacen(
                "\"session_id\":",
                "\"session_id\":\"duplicate\",\"session_id\":",
                1,
            ),
            json.replacen("\"byte_start\":7", "\"byte_start\":true", 1),
            json.replacen("\"byte_start\":7", "\"byte_start\":9007199254740992", 1),
            json.replacen("\"session-1\"", "\"\\ud800\"", 1),
            json.replacen("\"p_cal\":1", "\"p_cal\":NaN", 1),
            json.replacen("{", "{\"unknown\":1,", 1),
        ] {
            assert!(TraceEvidenceReport::verify(bad.as_bytes(), |_| Ok(FILE.to_vec())).is_err());
        }
        let nested = "[".repeat(129) + &"]".repeat(129);
        assert!(TraceEvidenceReport::verify(nested.as_bytes(), |_| Ok(FILE.to_vec())).is_err());
    }

    #[test]
    fn jcs_uses_utf16_order_and_ecmascript_numbers() {
        let value = serde_json::json!({"\u{e000}": 1e30, "\u{1f600}": -0.0});
        let expected = "{\"\u{1f600}\":0,\"\u{e000}\":1e+30}";
        assert_eq!(
            String::from_utf8(canonical(&value).unwrap()).unwrap(),
            expected
        );
    }

    #[test]
    fn identities_paths_and_empty_spans_fail_closed() {
        for path in ["../secret", "/absolute", "src\\file", "C:file", "src//file"] {
            let mut c = citation();
            c.file = path.into();
            assert!(c.verify_bytes(FILE).is_err());
        }
        let mut c = citation();
        c.commit = "main".into();
        assert!(c.verify_bytes(FILE).is_err());
        assert!(PinnedCitation::from_bytes(
            "c".into(),
            "r".into(),
            "a".repeat(40),
            "f".into(),
            FILE,
            1..1
        )
        .is_err());
        assert!(TraceEvidenceReport::new("s".into(), vec![entry(), entry()]).is_err());
    }

    #[test]
    fn from_file_line_pins_exact_byte_span_and_verifies() {
        let src = b"line one\n    pub struct Cache { pub cap: usize }\nline three\n";
        let c = PinnedCitation::from_file_line(
            "ax".into(),
            "xerj".into(),
            "b".repeat(40),
            "src/cache.rs".into(),
            src,
            2,
            Some("pub struct Cache"),
        )
        .unwrap();
        assert_eq!(c.line_start, 2);
        assert_eq!(c.line_end, 2);
        let [start, end] = c.byte_span();
        assert_eq!(&src[start as usize..end as usize], b"pub struct Cache");
        c.verify_bytes(src).unwrap();

        // Full-line pin when excerpt is None.
        let full = PinnedCitation::from_file_line(
            "ax".into(),
            "xerj".into(),
            "b".repeat(40),
            "src/cache.rs".into(),
            src,
            2,
            None,
        )
        .unwrap();
        let [s, e] = full.byte_span();
        assert_eq!(
            &src[s as usize..e as usize],
            b"    pub struct Cache { pub cap: usize }"
        );
        full.verify_bytes(src).unwrap();

        // Excerpt on wrong line is rejected.
        assert!(PinnedCitation::from_file_line(
            "ax".into(),
            "xerj".into(),
            "b".repeat(40),
            "src/cache.rs".into(),
            src,
            1,
            Some("pub struct Cache"),
        )
        .is_err());
    }

    #[test]
    fn resolve_corpus_pin_uses_git_head_or_catalog_digest() {
        let dir = tempfile::tempdir().unwrap();
        let pin = resolve_corpus_pin(dir.path(), Some("run-2026-12-13"));
        assert_eq!(pin.kind, CorpusPinKind::CatalogDigest);
        assert!(hex(&pin.pin, 40), "{}", pin.pin);

        // Simulated git repo with loose ref.
        let sha = "c".repeat(40);
        let git = dir.path().join(".git");
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join("refs/heads/main"), format!("{sha}\n")).unwrap();
        let git_pin = resolve_corpus_pin(dir.path(), Some("run-2026-12-13"));
        assert_eq!(git_pin.kind, CorpusPinKind::GitCommit);
        assert_eq!(git_pin.pin, sha);
    }

    #[test]
    fn calibrated_retrieval_confidence_and_local_evidence_report_verify() {
        let conf = calibrated_retrieval_confidence(&[25.0, 10.0]);
        conf.validate().unwrap();
        assert!(conf.p_raw > 0.5);
        assert!(conf.p_cal <= conf.p_raw);
        assert!(conf.ece <= 0.04, "held-out ECE {}", conf.ece);

        let src = b"fn alpha() {}\nfn beta() {}\n";
        let pin = CorpusPin {
            kind: CorpusPinKind::GitCommit,
            pin: "d".repeat(40),
            repository: "demo".into(),
        };
        let hits = vec![LocalHitRef {
            file: "src/lib.rs".into(),
            line: 2,
            excerpt: "fn beta() {}".into(),
            score: 18.0,
        }];
        let ctx = AnswerEvidence {
            session_id: "sess-local".into(),
            tool_call_id: "call-local-1".into(),
            question: "where is beta".into(),
            shown_answer: "src/lib.rs:2\nfn beta() {}".into(),
            confidence: None,
            p_min: DEFAULT_P_MIN,
            coverage_gaps: vec![],
        };
        let report =
            local_evidence_report("ax", &pin, &hits, ctx, |_| Ok(Some(src.to_vec()))).unwrap();
        let e = &report.entries[0];
        assert!(e.confidence.is_some());
        assert_eq!(e.citations.len(), 1);
        assert!(e.abstain && e.escalate);
        assert!(e
            .abstain_reason
            .as_deref()
            .unwrap()
            .contains("calibrated confidence below threshold"));
        let jcs = report.to_jcs().unwrap();
        TraceEvidenceReport::verify(&jcs, |_| Ok(src.to_vec())).unwrap();
    }
}
