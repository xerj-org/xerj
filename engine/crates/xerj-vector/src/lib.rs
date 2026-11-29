//! # xerj-vector
//!
//! Vector search engine for the xerj search engine.
//!
//! Provides:
//! - [`distance`] — Distance metrics (Cosine, L2, DotProduct)
//! - [`hnsw`]     — Hierarchical Navigable Small World graph index
//! - [`quantizer`]— Scalar quantization for memory-efficient storage
//! - [`search`]   — High-level KNN search interface
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "unit tests may start std threads; the #1122 rule (engine/clippy.toml) guards the shipped node"
    )
)]

pub mod distance;
pub mod hnsw;
pub mod quantizer;
pub mod search;
pub mod sq8_codes;

pub use distance::{compute_distance, cosine, dot_product, l2_squared, DistanceMetric};
pub use hnsw::{CompactStats, HnswIndex, HnswParams};
pub use quantizer::{
    NoneQuantizer, QuantizedData, QuantizedVectors, Quantizer, Scalar8Quantizer, Sq8Params,
};
pub use search::{SearchResult, VectorSearcher};
pub use sq8_codes::Sq8CodeStore;

pub use xerj_common::Result;
