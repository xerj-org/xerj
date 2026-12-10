//! Which passages of a long `semantic_text` value an in-process model embeds.
//!
//! The ingest chunker cuts a field into 512-character passages with a
//! 64-character overlap, and every passage costs one row of a BERT forward
//! pass. On CPU that is the whole price of neural ingest: the `neural_cpu`
//! example measured 59-100 CPU-ms per real code passage on this repository's
//! aarch64 build host, and autoindex stores a source file as ONE record whose
//! body is the whole file — `xerj-autoindex/src/lib.rs` and `aggs.rs` alone
//! are 1,810 and 1,573 passages. On the 49 MB XERJ snapshot the code bodies
//! were 58,439 of 98,902 passages (59%) and the rc.106 candidate spent 33 min
//! embedding them where the lexical embedder took 1m43s.
//!
//! A sentence encoder does not need every passage of a file to place the
//! file: the semantic leg of hybrid search finds *which file* talks about a
//! concept, and BM25 still indexes every byte of it. So a field longer than
//! the budget embeds a bounded, representative subset:
//!
//! * passage 0 always (the file header, module docs, the section lead);
//! * then the passages that read most like natural language — comment and
//!   doc-comment lines first, prose lines next, definition lines after —
//!   because that is the text a natural-language query embeds closest to;
//! * returned in document order, so stored offsets stay ascending.
//!
//! Peers bound per-document embedding work the same way: Meilisearch renders
//! each document through a template capped at 400 bytes and embeds that one
//! string (`crates/milli/src/prompt/mod.rs:74-76`, `default_max_bytes`).
//! This keeps more than that (a budget of passages instead of one prefix)
//! and keeps passage-level max-sim scoring for what it does embed.
//!
//! Selection is a pure function of the passage texts and the budget, so the
//! same document always gets the same vectors, whatever batch it arrived in.

/// Score how much a passage reads like natural language, in `[0, 3]`.
///
/// Per line: comment / doc-comment lines weigh 3, prose-looking lines 2,
/// definition lines 1, everything else 0; weighted by line length and
/// divided by the passage length. Cheap (one pass, no allocation).
pub fn natural_language_score(passage: &str) -> f32 {
    let mut weighted = 0usize;
    let mut total = 0usize;
    for line in passage.lines() {
        let trimmed = line.trim();
        let len = trimmed.len();
        total += len;
        if len == 0 {
            continue;
        }
        weighted += len * line_weight(trimmed);
    }
    if total == 0 {
        0.0
    } else {
        weighted as f32 / total as f32
    }
}

fn line_weight(line: &str) -> usize {
    const COMMENT: [&str; 9] = ["//", "#", "/*", "* ", "--", "\"\"\"", "'''", ";;", "<!--"];
    const DEFINITION: [&str; 16] = [
        "fn ",
        "pub ",
        "def ",
        "class ",
        "struct ",
        "enum ",
        "trait ",
        "impl ",
        "interface ",
        "func ",
        "function ",
        "type ",
        "async fn ",
        "const ",
        "static ",
        "module ",
    ];
    if COMMENT.iter().any(|m| line.starts_with(m)) || line == "*" {
        return 3;
    }
    if DEFINITION.iter().any(|m| line.starts_with(m)) {
        return 1;
    }
    // Prose: mostly letters and spaces, and at least four words.
    let mut letters = 0usize;
    let mut spaces = 0usize;
    for c in line.chars() {
        if c.is_alphabetic() {
            letters += 1;
        } else if c == ' ' {
            spaces += 1;
        }
    }
    let chars = line.chars().count().max(1);
    if spaces >= 3 && (letters + spaces) * 10 >= chars * 8 {
        2
    } else {
        0
    }
}

/// Positions of the passages to embed when `passages` exceeds `budget`, in
/// ascending order. `budget == 0` (no budget) or a short field keeps all.
pub fn representative_passages<S: AsRef<str>>(passages: &[S], budget: usize) -> Vec<usize> {
    if budget == 0 || passages.len() <= budget {
        return (0..passages.len()).collect();
    }
    let mut scored: Vec<(usize, f32)> = passages
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, p)| (i, natural_language_score(p.as_ref())))
        .collect();
    // Highest score first; equal scores keep document order (stable sort).
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut keep: Vec<usize> = std::iter::once(0)
        .chain(scored.into_iter().take(budget - 1).map(|(i, _)| i))
        .collect();
    keep.sort_unstable();
    keep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_fields_and_no_budget_keep_every_passage() {
        let passages = ["a", "b", "c"];
        assert_eq!(representative_passages(&passages, 0), vec![0, 1, 2]);
        assert_eq!(representative_passages(&passages, 3), vec![0, 1, 2]);
        assert_eq!(representative_passages(&passages, 8), vec![0, 1, 2]);
    }

    #[test]
    fn budget_keeps_the_head_and_the_most_natural_language_passages_in_order() {
        let code = "let x = a.b(c)?;\nmatch y { Some(z) => z, None => 0 }\n";
        let doc = "/// Retries a bulk request after the server timed out.\n\
                   /// The retry is bounded by the patience window.\n";
        let prose = "This section explains how the retry budget is spent over time.\n";
        let passages = [code, code, doc, code, prose, code];
        assert_eq!(representative_passages(&passages, 3), vec![0, 2, 4]);
    }

    #[test]
    fn selection_is_deterministic_and_bounded() {
        let passages: Vec<String> = (0..100).map(|i| format!("x{i} = y{i};")).collect();
        let first = representative_passages(&passages, 8);
        assert_eq!(first.len(), 8);
        assert_eq!(first, representative_passages(&passages, 8));
        // Ties keep document order: an all-code field keeps its first passages.
        assert_eq!(first, (0..8).collect::<Vec<_>>());
    }

    #[test]
    fn comments_outscore_prose_and_prose_outscores_code() {
        let comment = natural_language_score("// the bulk timeout is retried\n");
        let prose = natural_language_score("the bulk timeout is retried here\n");
        let code = natural_language_score("x.retry(timeout)?;\n");
        assert!(comment > prose && prose > code, "{comment} {prose} {code}");
    }
}
