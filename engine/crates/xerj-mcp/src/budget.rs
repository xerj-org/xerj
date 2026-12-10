//! The time budget of one `xerj prefetch` call, as the stages of the
//! `xerj_search` pipeline see it.
//!
//! `xerj prefetch` runs before an agent's first turn with a time budget
//! (4 s by default, the budget the Claude Code hooks pass). Before this, the budget was only an outer timeout: a
//! reply that missed it by any margin — a slow semantic leg, a slow
//! answer-lines read — was thrown away whole, and the prompt got the
//! literal page (lines read from disk, ordered by word rarity) or nothing.
//! On the rc.106 candidate-2 node that happened on most code prompts:
//! prefetch p50 3.0 s against its 3 s budget, natural-form top-1 .125 where
//! the ranked reply had .375.
//!
//! Inside a [`scope`], each optional stage finishes by the deadline or is
//! left out, so the ranked page survives:
//!
//! * the semantic kNN leg: if it has not answered by [`Policy::semantic_until`]
//!   (the last quarter of the budget, at least [`SEMANTIC_RESERVE`], is kept
//!   for what follows it), the reply is the BM25 leg alone (the reply that
//!   prefetch's old half-budget BM25 fallback request produced, without
//!   sending the search a second time);
//! * the answer-lines read (`deepen`) and a needed re-anchoring lookup:
//!   until [`RENDER_RESERVE`] before the deadline; late, the entries keep
//!   the lines the search returned;
//! * hints a prefetch never prints (staleness, unindexed files, zero-hit
//!   reasons) are not computed.
//!
//! Outside a scope (`xerj search`, the MCP server) there is no deadline and
//! every stage runs to completion, exactly as before.

use std::future::Future;
use std::time::{Duration, Instant};

/// The least time kept after the semantic leg's cut for fusion, re-anchoring,
/// the answer-lines read and rendering ([`semantic_reserve`]).
pub(crate) const SEMANTIC_RESERVE: Duration = Duration::from_millis(300);
/// Time kept after an optional read (answer lines, re-anchoring) for the
/// rest of the reply: compaction, the floor's annotation, rendering.
pub(crate) const RENDER_RESERVE: Duration = Duration::from_millis(60);

/// The part of a `budget` kept after the semantic leg's cut: a quarter of
/// it, at least [`SEMANTIC_RESERVE`]. What follows the legs needs it, the
/// answer-lines read above all: 250 ms p50, 340 ms p90, 440 ms max on the
/// code corpus (rc.106 lane 16, a node with lane 14's projection). With 300
/// ms kept, a semantic leg that answered late left no room for that read:
/// on a node whose semantic leg over one index took 2.4 s, `xerj prefetch
/// --timeout-ms 3000` printed code pages at 2,973 ms p50 with the read cut
/// (answer line on the page for 15 of 41 keyword forms, against 23 for the
/// candidate-2 client, whose half-budget BM25 request left it the time).
pub(crate) fn semantic_reserve(budget: Duration) -> Duration {
    (budget / 4).max(SEMANTIC_RESERVE)
}

/// What a budgeted call allows.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    /// When the reply must be ready.
    pub deadline: Instant,
    /// When the semantic leg is cut, if [`Policy::semantic_optional`]: the
    /// deadline less [`semantic_reserve`].
    pub semantic_until: Instant,
    /// Compute hints (staleness, unindexed files, zero-hit reasons). A
    /// prefetch prints none of them.
    pub hints: bool,
    /// The semantic leg may be cut (`mode: auto`). An explicit `hybrid`
    /// asked for it, so it is waited for.
    pub semantic_optional: bool,
}

impl Policy {
    /// A budget of `budget` from now.
    pub(crate) fn new(budget: Duration, hints: bool, semantic_optional: bool) -> Policy {
        let now = Instant::now();
        let deadline = now + budget;
        Policy {
            deadline,
            semantic_until: deadline
                .checked_sub(semantic_reserve(budget))
                .unwrap_or(now)
                .max(now),
            hints,
            semantic_optional,
        }
    }
}

tokio::task_local! {
    static POLICY: Policy;
}

/// Run `f` under `policy` (`None`: no budget).
pub(crate) async fn scope<F: Future>(policy: Option<Policy>, f: F) -> F::Output {
    match policy {
        Some(p) => POLICY.scope(p, f).await,
        None => f.await,
    }
}

fn current() -> Option<Policy> {
    POLICY.try_with(|p| *p).ok()
}

/// The deadline of the current call, if it has one.
pub(crate) fn deadline() -> Option<Instant> {
    current().map(|p| p.deadline)
}

/// Does the current call want hints? (Always, outside a budgeted call.)
pub(crate) fn hints_wanted() -> bool {
    current().is_none_or(|p| p.hints)
}

/// The semantic leg: cut at [`Policy::semantic_until`] when the call allows
/// it, else waited for.
pub(crate) async fn semantic<F: Future>(f: F) -> Option<F::Output> {
    match current() {
        Some(p) if p.semantic_optional => {
            tokio::time::timeout_at(tokio::time::Instant::from_std(p.semantic_until), f)
                .await
                .ok()
        }
        _ => Some(f.await),
    }
}

/// `f` to completion, or `None` when the current call's deadline minus
/// `reserve` passes first. Without a deadline, always `Some`.
pub(crate) async fn until<F: Future>(reserve: Duration, f: F) -> Option<F::Output> {
    match deadline() {
        None => Some(f.await),
        Some(d) => {
            let at = d.checked_sub(reserve).unwrap_or(d);
            tokio::time::timeout_at(tokio::time::Instant::from_std(at), f)
                .await
                .ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn without_a_scope_every_stage_runs_and_hints_are_on() {
        assert!(deadline().is_none());
        assert!(hints_wanted());
        let r = until(RENDER_RESERVE, async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            7
        })
        .await;
        assert_eq!(r, Some(7));
    }

    #[tokio::test]
    async fn a_late_stage_is_cut_at_the_deadline_minus_its_reserve() {
        let policy = Policy::new(Duration::from_millis(200), false, true);
        let (late, quick, hints) = scope(Some(policy), async {
            let late = until(Duration::from_millis(100), async {
                tokio::time::sleep(Duration::from_secs(5)).await;
            })
            .await;
            let quick = until(Duration::ZERO, async { 3 }).await;
            (late, quick, hints_wanted())
        })
        .await;
        assert!(late.is_none());
        assert_eq!(quick, Some(3));
        assert!(!hints);
        // The scope ends with the call.
        assert!(deadline().is_none());
    }

    /// The semantic leg is cut a quarter of the budget before the deadline
    /// (at least 300 ms), so the answer-lines read that follows it fits. At
    /// a 2 s budget a leg answering at 1.6 s is cut (at 1.5 s); kept only
    /// 300 ms, it was waited for and left 100 ms for the read.
    #[tokio::test]
    async fn the_semantic_leg_leaves_a_quarter_of_the_budget() {
        assert_eq!(
            semantic_reserve(Duration::from_millis(4000)),
            Duration::from_millis(1000)
        );
        assert_eq!(
            semantic_reserve(Duration::from_millis(800)),
            SEMANTIC_RESERVE
        );
        let p = Policy::new(Duration::from_millis(4000), false, true);
        assert_eq!(p.deadline - p.semantic_until, Duration::from_millis(1000));
        let tiny = Policy::new(Duration::from_millis(100), false, true);
        assert!(tiny.semantic_until <= tiny.deadline);

        let started = Instant::now();
        let leg = scope(
            Some(Policy::new(Duration::from_millis(2000), false, true)),
            async {
                semantic(async {
                    tokio::time::sleep(Duration::from_millis(1600)).await;
                    "hybrid"
                })
                .await
            },
        )
        .await;
        assert_eq!(leg, None, "a leg answering at 1.6 s of a 2 s budget is cut");
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(1400), "{waited:?}");
        assert!(waited < Duration::from_millis(1600), "{waited:?}");

        // `--mode hybrid` asked for the leg: it is waited for.
        let kept = scope(
            Some(Policy::new(Duration::from_millis(400), false, false)),
            async {
                semantic(async {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    "hybrid"
                })
                .await
            },
        )
        .await;
        assert_eq!(kept, Some("hybrid"));
    }
}
