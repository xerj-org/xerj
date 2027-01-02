//! A pack's regular expression. `regex` runs in linear time; the few patterns
//! with look-around, which it refuses, go to the backtracking engine under a
//! step limit, so a pack cannot stall an index run.

use anyhow::{anyhow, Result};

#[derive(Debug, Clone)]
pub enum Pattern {
    Linear(regex::Regex),
    LookAround(Box<fancy_regex::Regex>),
}

impl Pattern {
    pub fn new(source: &str) -> Result<Pattern> {
        if let Ok(re) = regex::Regex::new(source) {
            return Ok(Pattern::Linear(re));
        }
        fancy_regex::RegexBuilder::new(source)
            .backtrack_limit(100_000)
            .build()
            .map(|re| Pattern::LookAround(Box::new(re)))
            .map_err(|e| anyhow!("bad pattern {source:?}: {e}"))
    }

    /// A pattern that runs out of steps does not match.
    pub fn is_match(&self, text: &str) -> bool {
        match self {
            Pattern::Linear(re) => re.is_match(text),
            Pattern::LookAround(re) => re.is_match(text).unwrap_or(false),
        }
    }
}
