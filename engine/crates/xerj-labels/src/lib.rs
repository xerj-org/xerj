//! Label packs (`docs/LABEL_PACKS.md`): layered knowledge about languages and
//! products, applied to code while it is indexed. This crate does no network I/O.

/// Raise when the analysis gives other labels for the same code and rules, so
/// that existing indices are labelled again.
pub const ANALYSIS_VERSION: u32 = 1;

pub mod advisory;
pub mod apply;
pub mod builtin;
pub mod c;
pub mod layer;
pub mod mount;
pub mod pack;
pub mod pattern;
pub mod registry;
pub mod resemble;

pub use apply::{Applied, Labels, Loaded};
pub use layer::{with_ancestors, Layer, Stack};
pub use mount::{Mount, Mounts};
pub use pack::Pack;
