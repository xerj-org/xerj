//! Scratch crate for porting small, exact behaviours from peer projects.
//!
//! Each module is one porting task. The public signatures are fixed (tests are
//! written against them); the bodies are yours to fill in.

pub mod backpressure;
pub mod blob_gc;
pub mod god_byte;
pub mod hnsw_select;
