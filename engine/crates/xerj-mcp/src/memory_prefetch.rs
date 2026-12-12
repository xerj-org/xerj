//! `xerj prefetch --memory <NS>`: the saved memories that match a prompt, as
//! one block for an agent's first turn.
//!
//! Why this exists (benchmarks/rc106-agent-vs-grep-2026-12, round 3, memory
//! suite): an agent given the MCP memory tools paid +35 % billed input and
//! about five more turns than an agent that wrote notes files and grepped
//! them. In all 24 save sessions it saved to the notes directory *and* to
//! XERJ, loaded the tool schemas with ToolSearch first, and in 12/12 recall
//! sessions it read the notes files anyway. A tool the agent has to call
//! cannot be cheaper than the `Write` it already makes. So the memory path
//! that is cheaper takes no tool call at all: the Claude Code hook stores
//! what the agent writes under a memory directory (PostToolUse) and, before
//! the next prompt's first turn, injects what this command prints.
//!
//! Output, or nothing (fail open, like `xerj prefetch`): a label line that
//! says how many of the namespace's memories are shown and whether that is
//! all of them, then each memory under a header naming its source (the file
//! it was captured from, else its id) and when it was saved. A memory that
//! fits the remaining byte budget is printed verbatim; one that does not is
//! cut to its lines that share words with the prompt, numbered, and marked
//! as an excerpt that names where the full text is.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::Ctx;

/// Memories a memory prefetch asks for.
pub(crate) const MEMORY_DEFAULT_K: u64 = 8;
/// Below this many bytes left, no further memory is started.
const MIN_ENTRY_BYTES: usize = 160;

/// One recalled memory, as rendered.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Memory {
    pub id: String,
    pub text: String,
    /// The file the memory was captured from (`metadata.path`), if any.
    pub path: Option<String>,
    /// When it was saved (`metadata.saved_at`), if recorded.
    pub saved_at: Option<String>,
}

/// The recall hits of a `/_memory/{ns}/_recall` reply.
#[cfg(test)]
pub(crate) fn memories(reply: &Value) -> Vec<Memory> {
    reply
        .get("hits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|h| {
            let text = h.get("text").and_then(Value::as_str)?.to_string();
            if text.trim().is_empty() {
                return None;
            }
            let meta = h.get("metadata");
            let s = |k: &str| {
                meta.and_then(|m| m.get(k))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            Some(Memory {
                id: h
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
                    .to_string(),
                text,
                path: s("path"),
                saved_at: s("saved_at"),
            })
        })
        .collect()
}

const STOP: &[&str] = &[
    "the", "and", "for", "are", "was", "were", "what", "which", "when", "where", "who", "whom",
    "why", "how", "does", "did", "that", "this", "with", "from", "into", "have", "has", "had",
    "there", "their", "about", "would", "should", "could", "after", "before", "you", "your", "any",
    "all", "not", "but", "they", "them", "then", "than", "its", "our",
];

/// Lower-cased query words worth matching lines on (3+ chars, not stop words).
pub(crate) fn query_terms(q: &str) -> Vec<String> {
    let stop: HashSet<&str> = STOP.iter().copied().collect();
    let mut seen = HashSet::new();
    q.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-' || c == '.'))
        .map(|t| t.trim_matches(|c| c == '.' || c == '-').to_lowercase())
        .filter(|t| t.chars().count() >= 3 && !stop.contains(t.as_str()))
        .filter(|t| seen.insert(t.clone()))
        .collect()
}

/// The lines of `text` that share words with the query, numbered from 1,
/// in file order, at most `cap` bytes. Empty when nothing matches.
pub(crate) fn excerpt(text: &str, terms: &[String], cap: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut scored: Vec<(usize, usize)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            let low = l.to_lowercase();
            let n = terms.iter().filter(|t| low.contains(t.as_str())).count();
            (n > 0 && !l.trim().is_empty()).then_some((n, i))
        })
        .collect();
    // Most matching words first; ties keep file order.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut keep: Vec<usize> = Vec::new();
    let mut used = 0usize;
    for (_, i) in scored {
        let len = format!("{}: {}\n", i + 1, lines[i]).len();
        if used + len > cap {
            continue;
        }
        used += len;
        keep.push(i);
    }
    keep.sort_unstable();
    keep.iter()
        .map(|&i| format!("{}: {}\n", i + 1, lines[i]))
        .collect()
}

/// Render the block: at most `budget` bytes (0 = no cap); empty when there
/// is nothing to show. `total` is the namespace's memory count when known.
pub(crate) fn render(
    ns: &str,
    mems: &[Memory],
    total: Option<u64>,
    query: &str,
    budget: usize,
) -> String {
    if mems.is_empty() {
        return String::new();
    }
    let cap = if budget == 0 { usize::MAX } else { budget };
    let terms = query_terms(query);
    let mut body = String::new();
    let mut shown = 0usize;
    let mut all_full = true;
    // The label is written last (it states what was shown); reserve for it.
    let reserve = 360usize.min(cap / 3);
    for (i, m) in mems.iter().enumerate() {
        let left = cap.saturating_sub(reserve + body.len());
        if left < MIN_ENTRY_BYTES {
            all_full = false;
            break;
        }
        let source = m.path.as_deref().unwrap_or(m.id.as_str());
        let when = m
            .saved_at
            .as_deref()
            .map(|t| format!(", saved {t}"))
            .unwrap_or_default();
        let full_head = format!("=== [{}] {source}{when}\n", i + 1);
        let text = m.text.trim_end();
        if full_head.len() + text.len() + 2 <= left {
            body.push_str(&full_head);
            body.push_str(text);
            body.push_str("\n\n");
            shown += 1;
            continue;
        }
        all_full = false;
        let where_full = match &m.path {
            Some(p) => format!("full text: {p}"),
            None => format!("full text: memory id {}", m.id),
        };
        let head = format!(
            "=== [{}] {source}{when} [excerpt: lines matching the prompt; {where_full}]\n",
            i + 1
        );
        // Later memories still get a share of what is left.
        let remaining_after = mems.len() - i - 1;
        let share = if remaining_after == 0 {
            left
        } else {
            left * 2 / 3
        };
        let ex = excerpt(text, &terms, share.saturating_sub(head.len() + 1));
        if ex.is_empty() {
            continue;
        }
        body.push_str(&head);
        body.push_str(&ex);
        body.push('\n');
        shown += 1;
    }
    if shown == 0 {
        return String::new();
    }
    let complete = all_full && total.is_some_and(|t| t as usize == shown);
    let count = match total {
        Some(t) => format!("{shown} of the {t} saved memories"),
        None => format!("{shown} saved memories"),
    };
    let label = if complete {
        format!(
            "XERJ memory (namespace \"{ns}\"): everything saved there, {count}, verbatim, best \
             match for this prompt first. Answer from it and cite the source in each header; \
             there is nothing else saved in this namespace."
        )
    } else {
        format!(
            "XERJ memory (namespace \"{ns}\"): {count}, best match for this prompt first, \
             verbatim (an [excerpt] keeps the lines that share words with the prompt, numbered, \
             and names where the full text is). Cite the source in each header."
        )
    };
    let out = format!("{label}\n\n{}", body.trim_end());
    if out.len() > cap {
        return crate::prefetch::clip(&out, cap).to_string();
    }
    out
}

/// The engine's namespace rule (xerj-api memory_api.rs `validate_namespace`):
/// checked here so a bad name never becomes a request path.
pub(crate) fn valid_namespace(ns: &str) -> Result<(), String> {
    let ok = !ns.is_empty()
        && ns.len() <= 200
        && ns
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && ns
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.'))
        && !ns.contains("..");
    if ok {
        Ok(())
    } else {
        Err(format!(
            "`{ns}` is not a memory namespace (a-z 0-9 _ - ., starting with a letter or digit)"
        ))
    }
}

/// Recall `ns` for `query` and render the block. `Err` on any failure (the
/// caller prints nothing).
pub(crate) async fn memory_block(
    ctx: &Ctx,
    ns: &str,
    query: &str,
    k: u64,
    hybrid: bool,
    budget: usize,
) -> Result<String, String> {
    valid_namespace(ns)?;
    let mut body = json!({"query": query, "k": k, "recency_weight": 0.4});
    if hybrid {
        body["hybrid"] = json!(true);
    }
    let recall_url = format!("{}/_memory/{ns}/_recall", ctx.base_url);
    let list_url = format!("{}/_memory/{ns}?size=1", ctx.base_url);
    let mut recall = ctx.client.post(&recall_url).json(&body);
    let mut list = ctx.client.get(&list_url);
    if let Some(a) = &ctx.auth {
        recall = recall.header("Authorization", a);
        list = list.header("Authorization", a);
    }
    let (r, l) = tokio::join!(recall.send(), list.send());
    let r = r.map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("recall: HTTP {}", r.status()));
    }
    let reply: Value = r.json().await.map_err(|e| e.to_string())?;
    let total = match l {
        Ok(resp) if resp.status().is_success() => resp
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("count").and_then(Value::as_u64)),
        _ => None,
    };
    let mems = memories_filtered_and_ranked(&reply, query, hybrid);
    if mems.is_empty() {
        return Ok(String::new());
    }
    Ok(render(ns, &mems, total, query, budget))
}

/// Filter weak unrelated neural hits (`(1+cos)/2` calibrated floor) and ensure
/// newer / non-superseded notes outrank older contradicting notes.
pub(crate) fn memories_filtered_and_ranked(
    reply: &Value,
    query: &str,
    hybrid: bool,
) -> Vec<Memory> {
    let terms = query_terms(query);
    let raw_hits = reply
        .get("hits")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut scored: Vec<(f64, bool, String, Memory)> = Vec::new();
    for h in raw_hits {
        let Some(text) = h.get("text").and_then(Value::as_str) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let score = h.get("score").and_then(Value::as_f64).unwrap_or(0.0);
        let low = text.to_lowercase();
        let term_hits = terms.iter().filter(|t| low.contains(t.as_str())).count();
        // Under neural hybrid, `(1+cos)/2` puts unrelated notes at ~0.50-0.66;
        // require either at least one query content term OR high cosine >= 0.78.
        if hybrid {
            if terms.is_empty() && score < 0.85 {
                continue;
            }
            if !terms.is_empty() && term_hits == 0 && score < 0.78 {
                continue;
            }
        }
        let meta = h.get("metadata");
        let s = |k: &str| {
            meta.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let saved_at = s("saved_at").or_else(|| {
            h.get("stored_at")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
        let is_superseded = low.contains("superseded by")
            || low.contains("deprecated in favor of")
            || low.contains("obsolete:");
        let is_superseding =
            meta.and_then(|m| m.get("supersedes")).is_some() || low.contains("supersedes ");
        let eff_score = if is_superseded {
            score * 0.65
        } else if is_superseding {
            score * 1.25
        } else {
            score
        };
        let mem = Memory {
            id: h
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string(),
            text: text.to_string(),
            path: s("path"),
            saved_at: saved_at.clone(),
        };
        scored.push((eff_score, is_superseded, saved_at.unwrap_or_default(), mem));
    }
    // Sort by effective score, preferring non-superseded & newer `saved_at`
    // when two notes are close in relevance (e.g. v1 vs v2 config updates).
    scored.sort_by(|a, b| {
        let close = (a.0 - b.0).abs() <= 0.15 * a.0.abs().max(b.0.abs()).max(1.0);
        if close {
            a.1.cmp(&b.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal))
        } else {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
        }
    });
    scored.into_iter().map(|(_, _, _, m)| m).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(id: &str, text: &str, path: Option<&str>) -> Memory {
        Memory {
            id: id.into(),
            text: text.into(),
            path: path.map(str::to_string),
            saved_at: Some("2026-12-09T11:40:00Z".into()),
        }
    }

    #[test]
    fn hits_parse_with_and_without_metadata() {
        let v = json!({"hits": [
            {"id": "a", "text": "alpha", "metadata": {"path": "notes/a.md", "saved_at": "t"}, "score": 2.0},
            {"id": "b", "text": "beta", "metadata": null, "score": 1.0},
            {"id": "c", "text": "   ", "score": 0.5}
        ]});
        let m = memories(&v);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].path.as_deref(), Some("notes/a.md"));
        assert_eq!(m[1].path, None);
        assert!(memories(&json!({"error": "x"})).is_empty());
    }

    #[test]
    fn everything_shown_in_full_says_so() {
        let ms = vec![
            mem(
                "f1",
                "# INC-2291\nRoot cause: snapshot repo on data volume.",
                Some("INC-2291.md"),
            ),
            mem(
                "f2",
                "# INC-2264\nRoot cause: expired TLS cert.",
                Some("INC-2264.md"),
            ),
        ];
        let s = render("ns1", &ms, Some(2), "root cause of the stall", 6000);
        assert!(
            s.contains("everything saved there, 2 of the 2 saved memories"),
            "{s}"
        );
        assert!(
            s.contains("=== [1] INC-2291.md, saved 2026-12-09T11:40:00Z\n# INC-2291\n"),
            "{s}"
        );
        assert!(s.contains("=== [2] INC-2264.md"), "{s}");
        // More memories in the namespace than were recalled: not "everything".
        let s = render("ns1", &ms, Some(5), "root cause", 6000);
        assert!(!s.contains("everything saved"), "{s}");
        assert!(s.contains("2 of the 5 saved memories"), "{s}");
    }

    #[test]
    fn an_oversized_memory_becomes_a_numbered_excerpt_within_budget() {
        let mut long = String::from("# Release planning rc.107\n");
        for i in 0..200 {
            long.push_str(&format!("filler line {i} about nothing in particular\n"));
        }
        long.push_str("Release captain: Sofia Brandt; branch cut 2026-12-16 14:00 UTC\n");
        let ms = vec![mem("r", &long, Some("rc107.md"))];
        for budget in [600usize, 1200, 3000] {
            let s = render(
                "ns",
                &ms,
                Some(1),
                "Who is release captain for rc.107?",
                budget,
            );
            assert!(s.len() <= budget, "{budget}: {}", s.len());
            assert!(
                s.contains("[excerpt: lines matching the prompt; full text: rc107.md]"),
                "{s}"
            );
            assert!(s.contains("202: Release captain: Sofia Brandt"), "{s}");
            assert!(!s.contains("everything saved"), "{s}");
        }
    }

    #[test]
    fn nothing_to_show_is_empty() {
        assert_eq!(render("ns", &[], Some(0), "q", 6000), "");
        // No line shares a word with the prompt and the memory does not fit.
        let ms = vec![mem("x", &"zzz\n".repeat(400), None)];
        assert_eq!(render("ns", &ms, Some(1), "captain", 500), "");
    }

    #[test]
    fn namespaces_follow_the_engine_rule() {
        assert!(valid_namespace("mem-3f2a9c").is_ok());
        assert!(valid_namespace("a.b_c-1").is_ok());
        for bad in ["", "Mem", "-x", "a/b", "a..b", "a b"] {
            assert!(valid_namespace(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn query_terms_drop_stop_words_and_duplicates() {
        let t =
            query_terms("What did we promise Halvorsen Freight? Who owns the promise, by when?");
        assert_eq!(t, vec!["promise", "halvorsen", "freight", "owns"]);
    }

    #[test]
    fn superseding_and_newer_memory_ranks_above_obsolete_v1() {
        let reply = json!({"hits": [
            {
                "id": "arch-db-v1",
                "text": "Architecture Decision v1: SQLite embedded database for local storage.",
                "score": 0.90,
                "stored_at": "2026-12-10T10:00:00Z",
                "metadata": {"type": "decision"}
            },
            {
                "id": "arch-db-v2",
                "text": "Architecture Decision v2 (supersedes arch-db-v1): Migrate database from SQLite to PostgreSQL 16.",
                "score": 0.84,
                "stored_at": "2026-12-10T10:05:00Z",
                "metadata": {"type": "decision", "supersedes": "arch-db-v1"}
            }
        ]});
        let ranked =
            memories_filtered_and_ranked(&reply, "what database architecture decision", false);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].id, "arch-db-v2");
        assert_eq!(ranked[0].saved_at.as_deref(), Some("2026-12-10T10:05:00Z"));
    }

    #[test]
    fn hybrid_memory_abstains_on_unrelated_low_cosine_hits() {
        let reply = json!({"hits": [
            {
                "id": "m1",
                "text": "Staging ES port is 9200 with zstd merge compression.",
                "score": 0.62,
                "metadata": {"path": "01-deploy.md", "saved_at": "2026-12-10T00:00:00Z"}
            }
        ]});
        assert!(memories_filtered_and_ranked(&reply, "purple banana smoothie", true).is_empty());
        assert!(memories_filtered_and_ranked(&reply, "what is 17 * 23?", true).is_empty());
        assert_eq!(
            memories_filtered_and_ranked(&reply, "staging ES port compression", true).len(),
            1
        );
    }
}
