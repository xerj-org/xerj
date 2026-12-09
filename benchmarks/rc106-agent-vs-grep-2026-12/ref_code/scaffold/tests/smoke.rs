// Visible smoke test: only checks that the crate builds. Behavioural tests are
// held out by the grader.
#[test]
fn crate_builds() {
    let _ = refport::hnsw_select::Heuristic { extend_candidates: false, keep_pruned: false };
}
