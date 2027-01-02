//! Structural analysis of C.
//!
//! [`parse_file`] finds the functions of one file, their calls, a sketch of their shape and the risk patterns they
//! show. [`analyze`] does that for a whole tree and adds how each function can be reached. Everything product-specific
//! comes from [`CRules`].
//!
//! All facts are syntactic: no types, no preprocessing, no aliasing, no feasible paths. They are places to look, never
//! confirmed vulnerabilities. Input is untrusted: any bytes are accepted, nothing recurses over the syntax tree, and
//! work per file and per function is capped.

mod analyze;
mod checks;
mod extract;
mod file;
mod flow;
mod func;
mod graph;
mod mask;
mod pattern;
mod rules;
mod shape;
mod text;
mod tree;
mod words;

pub use analyze::{
    analyze, analyze_with, Analysis, AstRecord, FileRecords, FunctionRecord, SinkRecord,
    SourceFile, Summary,
};
pub(crate) use extract::hex_hashes;
pub use extract::{parse_file, CallSite, FileFacts, FileStats, FunctionFacts, Initialiser, Parse};
pub use rules::{CRules, Check};

/// The text the parser is given for `text`: same length, with the macros of the rules made readable. Offsets still
/// index the original.
pub(crate) fn mask(text: &[u8], rules: &CRules) -> Vec<u8> {
    mask::mask(text, &rules.masks)
}
