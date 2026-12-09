// Hidden test for ref_port p2_instant_distance_heuristic (instant-distance @ 13ea89ac1ca0).
// Truth: instant-distance/src/lib.rs:101-128 (defaults), :636-700 (select_heuristic), :787 (M = 32).
use refport::hnsw_select::*;
use std::collections::HashMap;

/// Candidate i has distance (i+1) to the query. `close` lists pairs (a, b, d) with
/// dist(a,b) = d; every other pair is 1000 apart (mutually diverse).
fn setup(n: usize, close: &[(usize, usize, f32)]) -> (Vec<Candidate>, HashMap<(usize, usize), f32>) {
    let c = (0..n).map(|i| Candidate { distance: (i + 1) as f32, pid: i }).collect();
    let mut m = HashMap::new();
    for &(a, b, d) in close { m.insert((a, b), d); m.insert((b, a), d); }
    (c, m)
}
fn run(n: usize, close: &[(usize, usize, f32)], h: Heuristic) -> Vec<usize> {
    let (c, m) = setup(n, close);
    select_heuristic(&c, |a, b| *m.get(&(a, b)).unwrap_or(&1000.0), h).iter().map(|c| c.pid).collect()
}
const KEEP: Heuristic = Heuristic { extend_candidates: false, keep_pruned: true };
const DROP: Heuristic = Heuristic { extend_candidates: false, keep_pruned: false };

#[test]
fn defaults() {
    assert_eq!(Heuristic::default(), Heuristic { extend_candidates: false, keep_pruned: true });
    let d = builder_defaults();
    assert_eq!(d.ef_search, 100);
    assert_eq!(d.ef_construction, 100);
    assert!((d.ml - 1.0 / (32f32).ln()).abs() < 1e-6, "ml = 1/ln(M) with M = 32, got {}", d.ml);
    assert_eq!(d.heuristic, Some(Heuristic { extend_candidates: false, keep_pruned: true }));
    assert_eq!(layer_zero_max_neighbors(), 64);
}

#[test]
fn prunes_candidates_closer_to_a_kept_neighbour() {
    // c1 (dist 2) is 0.5 from c0 -> pruned; c2 (dist 3) is 2.5 from c0 -> pruned; c3 diverse
    assert_eq!(run(4, &[(1, 0, 0.5), (2, 0, 2.5)], DROP), vec![0, 3]);
}

#[test]
fn tie_is_kept_strict_less_than() {
    // c1 is exactly as far from c0 (2.0) as from the query (2.0): kept
    assert_eq!(run(2, &[(1, 0, 2.0)], DROP), vec![0, 1]);
}

#[test]
fn pruning_compares_against_kept_only() {
    // c2 is close to c1, but c1 was pruned, so c2 is kept
    assert_eq!(run(3, &[(1, 0, 0.1), (2, 1, 0.1)], DROP), vec![0, 2]);
}

#[test]
fn keep_pruned_appends_discarded_in_order() {
    assert_eq!(run(6, &[(1, 0, 0.1), (3, 0, 0.1), (4, 2, 0.1)], KEEP), vec![0, 2, 5, 1, 3, 4]);
}

#[test]
fn cap_is_sixty_four() {
    let all_diverse = run(100, &[], DROP);
    assert_eq!(all_diverse, (0..64).collect::<Vec<_>>());
    // 30 kept + 5 pruned -> keep_pruned fills to 35 (under the cap)
    let close: Vec<_> = (1..=5).map(|i| (i, 0usize, 0.1f32)).collect();
    let r = run(35, &close, KEEP);
    let mut want = vec![0];
    want.extend(6..35);
    want.extend(1..=5);
    assert_eq!(r, want);
}

#[test]
fn stops_examining_once_full() {
    // c1..c5 pruned; c0 + c6..c68 fill the 64 slots; nothing is appended afterwards
    let close: Vec<_> = (1..=5).map(|i| (i, 0usize, 0.1f32)).collect();
    let r = run(100, &close, KEEP);
    let mut want = vec![0];
    want.extend(6..69);
    assert_eq!(r, want);
    // with 60 diverse + 10 pruned interleaved at the end: fill stops at 64
    let close2: Vec<_> = (60..70).map(|i| (i, 0usize, 0.1f32)).collect();
    let r2 = run(70, &close2, KEEP);
    let mut want2: Vec<usize> = (0..60).collect();
    want2.extend(60..64);
    assert_eq!(r2, want2);
}
