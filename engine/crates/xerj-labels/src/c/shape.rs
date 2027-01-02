//! The shape of a function: a sketch that stays the same when variables, types, fields and literals are renamed.
//!
//! The body becomes a list of tokens in which only callees, constants and syntax keep their text. Every run of seven
//! tokens is hashed and the smallest hashes are kept, so two sketches can be compared whatever the sizes of the
//! functions.

use super::func::Func;
use super::text;
use super::tree::{F, K};
use std::collections::HashSet;

/// Tokens per hash.
const RUN: usize = 7;

/// Hashes kept.
const SKETCH: usize = 256;

impl Func<'_, '_> {
    pub fn shape(&self) -> Vec<u32> {
        let t = &self.tree;
        let callees: HashSet<_> = self
            .calls
            .iter()
            .filter_map(|c| t.field(c.node, F::Function))
            .collect();
        // All tokens in one buffer, each followed by a space, so that a run is a slice of it.
        let mut text: Vec<u8> = Vec::new();
        let mut starts = Vec::new();
        for n in t.subtree(self.body).filter(|&n| !t.has_kids(n)) {
            let token: &[u8] = match t.k(n) {
                K::Identifier if callees.contains(&n) || text::is_caps(self.source(n)) => {
                    self.source(n)
                }
                K::Identifier => b"V",
                K::TypeIdentifier | K::PrimitiveType => b"T",
                K::FieldIdentifier => b"F",
                K::StringLiteral => b"S",
                K::NumberLiteral => b"N",
                K::CharLiteral => b"C",
                K::OpenBrace | K::CloseBrace | K::Semicolon | K::CommaSign => continue,
                _ => t.kind_name(n).as_bytes(),
            };
            starts.push(text.len());
            text.extend_from_slice(token);
            text.push(b' ');
        }
        if starts.is_empty() {
            return Vec::new();
        }
        if starts.len() < RUN {
            // The reference reads the text as Latin-1 here and hashes it as UTF-8.
            let whole: String = text[..text.len() - 1].iter().map(|&b| b as char).collect();
            return vec![crc32fast::hash(whole.as_bytes())];
        }
        starts.push(text.len());
        let mut hashes: Vec<u32> = starts
            .windows(RUN + 1)
            .map(|w| crc32fast::hash(&text[w[0]..w[RUN] - 1]))
            .collect();
        hashes.sort_unstable();
        hashes.dedup();
        hashes.truncate(SKETCH);
        hashes
    }
}
