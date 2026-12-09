//! Heuristic neighbour selection for an HNSW graph, ported from the
//! `instant-distance` crate.

/// Neighbour-selection heuristic parameters.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Heuristic {
    /// Also consider the neighbours of each candidate (out of scope here:
    /// tests always pass `false`).
    pub extend_candidates: bool,
    /// Fill remaining slots with pruned candidates.
    pub keep_pruned: bool,
}

impl Default for Heuristic {
    /// The peer's default heuristic parameters.
    fn default() -> Self {
        todo!("port the peer's Heuristic::default()")
    }
}

/// The peer's index builder defaults.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct BuilderDefaults {
    pub ef_search: usize,
    pub ef_construction: usize,
    /// Level-generation multiplier.
    pub ml: f32,
    /// `None` = the builder selects neighbours without the heuristic.
    pub heuristic: Option<Heuristic>,
}

/// The peer's `Builder::default()` values.
pub fn builder_defaults() -> BuilderDefaults {
    todo!("port the peer's Builder::default()")
}

/// Maximum number of neighbours a node keeps on layer zero in the peer.
pub fn layer_zero_max_neighbors() -> usize {
    todo!("port the peer's layer-zero neighbour cap")
}

/// A candidate neighbour: its distance to the point being inserted, and its id.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Candidate {
    pub distance: f32,
    pub pid: usize,
}

/// Select the neighbours of the point being inserted from `candidates`, the
/// way the peer's heuristic selection does on layer zero.
///
/// * `candidates` - sorted nearest first (by `distance`).
/// * `dist(a, b)` - distance between the points with ids `a` and `b`.
/// * `params.extend_candidates` is always `false` in tests.
///
/// Returns the selected candidates in the order the peer leaves them.
pub fn select_heuristic(
    candidates: &[Candidate],
    dist: impl Fn(usize, usize) -> f32,
    params: Heuristic,
) -> Vec<Candidate> {
    let _ = (candidates, &dist, params);
    todo!("port the peer's heuristic neighbour selection")
}
