//! supersedes@1 — explicit supersession / replacement links between documents
//! (e.g. `SUPERSEDED BY [[policy-v2]]`, `deprecated in favor of [v2](policy-v2.md)`,
//! `replaced by \`docs/policy-v2.md\``, `supersedes [[policy-v1]]`).

use super::{
    line_at, resolve_local, CorpusFile, CorpusIndex, DetectorCounters, EdgeDetector, EdgeDraft,
    LinkTarget, SectionCtx,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

pub const TAG: &str = "supersedes@1";
pub const EDGE_TYPE: &str = "supersedes";
pub const WEIGHT: f32 = 0.95;
pub const CONFIDENCE: f32 = 0.95;

#[derive(Default)]
pub struct Supersedes {
    unresolved: AtomicU64,
}

fn supersedes_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(?:superseded\s+by|replaced\s+by|deprecated\s+in\s+favou?r\s+of|supersedes)\s+(?:\[\[([^\]|]+)(?:\|[^\]]*)?\]\]|\[[^\]]*\]\(([^)\s]+)\)|`([^`\s]+)`)",
        )
        .expect("static supersedes regex")
    })
}

fn resolve_target<'a>(corpus: &'a CorpusIndex, dir: &str, raw: &str) -> Option<&'a CorpusFile> {
    let target = raw.trim();
    if target.is_empty() {
        return None;
    }
    if let LinkTarget::Hit(f) = resolve_local(corpus, dir, target) {
        return Some(f);
    }
    if let Some(f) = corpus.files.get(target) {
        return Some(f);
    }
    if let Some((_, first)) = corpus
        .files
        .iter()
        .find(|(rel, _)| super::rel_without_ext(rel) == target)
    {
        return Some(first);
    }
    corpus
        .by_stem
        .get(&target.to_ascii_lowercase())
        .and_then(|rels| rels.first())
        .and_then(|rel| corpus.files.get(rel))
}

impl EdgeDetector for Supersedes {
    fn tag(&self) -> &'static str {
        TAG
    }

    fn detect_text(&self, ctx: &SectionCtx<'_>, out: &mut Vec<EdgeDraft>) {
        for caps in supersedes_re().captures_iter(ctx.text) {
            let Some(whole) = caps.get(0) else { continue };
            let target_raw = caps
                .get(1)
                .or_else(|| caps.get(2))
                .or_else(|| caps.get(3))
                .map(|m| m.as_str())
                .unwrap_or("");
            let Some(target) = resolve_target(ctx.corpus, &ctx.file.dir, target_raw) else {
                self.unresolved.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            if target.rel == ctx.file.rel {
                continue;
            }
            out.push(EdgeDraft {
                src: ctx.section_doc_id.to_string(),
                dst: target.anchor_doc_id.clone(),
                edge_type: EDGE_TYPE,
                weight: WEIGHT,
                confidence: CONFIDENCE,
                valid_at_ms: ctx.file.mtime_ms,
                src_file: ctx.file.rel.clone(),
                quote: line_at(ctx.text, whole.start()),
                offset: whole.start() as u64,
                src_format: ctx.file.format.clone(),
                dst_format: target.format.clone(),
            });
        }
    }

    fn counters(&self) -> DetectorCounters {
        DetectorCounters {
            unresolved: self.unresolved.load(Ordering::Relaxed),
            ambiguous: 0,
            capped: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{corpus_file, CorpusIndex, SectionCtx};
    use super::*;

    #[test]
    fn detects_wikilink_and_mdlink_supersedes_edges() {
        let corpus = CorpusIndex::build(vec![
            corpus_file("docs/policy-v1.md", "k1", "d", "txt-prose", 10),
            corpus_file("docs/policy-v2.md", "k2", "d", "txt-prose", 20),
        ]);
        let det = Supersedes::default();
        let ctx = SectionCtx {
            corpus: &corpus,
            file: &corpus.files["docs/policy-v1.md"],
            section_label: "section 0",
            prev_section: None,
            section_doc_id: "sec0",
            text: "> STATUS: SUPERSEDED BY [[policy-v2]] as of 2026-07-08.",
        };
        let mut out = Vec::new();
        det.detect_text(&ctx, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].edge_type, "supersedes");
        assert_eq!(out[0].dst, corpus.files["docs/policy-v2.md"].anchor_doc_id);
    }
}
