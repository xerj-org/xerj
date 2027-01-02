//! Current functions that resemble a function as it was before a security fix.
//!
//! Similarity is the cosine over three kinds of token, weighted by how rare
//! each is in the tree: called names, normalised syntax-tree shingles and risk
//! features. The result is a list of candidates to read, not findings.

use std::collections::{BTreeSet, HashMap, HashSet};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// A fix that changed more functions than this is a tree-wide change.
const SWEEP: usize = 100;
/// Candidates kept per past function.
const TOP: usize = 15;
const MIN_SCORE: f64 = 0.30;
/// Smaller functions resemble everything.
const MIN_TOKENS: usize = 8;

/// What the match needs to know about a function of the indexed tree.
#[derive(Debug, Clone, Default)]
pub struct Candidate {
    pub path: String,
    pub name: String,
    pub calls: Vec<String>,
    pub shape: Vec<u32>,
    pub features: Vec<String>,
}

/// The parts of a pack's bug record the match reads.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Bug {
    #[serde(rename = "_id")]
    pub id: String,
    pub advisory: String,
    pub bug_class: String,
    pub path: String,
    pub name: String,
    pub calls_before: Vec<String>,
    pub calls_after: Vec<String>,
    #[serde(with = "crate::c::hex_hashes")]
    pub shape_before: Vec<u32>,
    pub features_before: Vec<String>,
    pub added_guards: Vec<String>,
    pub diff: String,
}

impl Bug {
    pub fn deserialize_from(record: &serde_json::Value) -> anyhow::Result<Bug> {
        use anyhow::Context;
        Bug::deserialize(record).context("a bug record is malformed")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Resemblance {
    /// Index into the candidates.
    #[serde(skip)]
    pub function: usize,
    /// Index into the bugs.
    #[serde(skip)]
    pub bug: usize,
    pub score: f64,
    pub same_name: bool,
    /// Calls the fix added that this function does not make.
    pub missing_guards: Vec<String>,
    pub shared_calls: Vec<String>,
    pub shared_features: Vec<String>,
}

/// Distinct tokens as integers.
#[derive(Default)]
struct Tokens<'a>(HashMap<Token<'a>, u32>);

#[derive(PartialEq, Eq, Hash)]
enum Token<'a> {
    Call(&'a str),
    Shape(u32),
    Feature(&'a str),
}

impl Token<'_> {
    fn weight(&self) -> f64 {
        match self {
            Token::Call(_) => 1.5,
            Token::Shape(_) => 1.0,
            Token::Feature(_) => 0.7,
        }
    }
}

impl<'a> Tokens<'a> {
    fn set(&mut self, calls: &'a [String], shape: &[u32], features: &'a [String]) -> Vec<u32> {
        let calls = calls.iter().map(|t| Token::Call(t));
        let features = features.iter().map(|t| Token::Feature(t));
        let mut out: Vec<u32> = calls
            .chain(shape.iter().map(|&t| Token::Shape(t)))
            .chain(features)
            .map(|key| {
                let next = self.0.len() as u32;
                *self.0.entry(key).or_insert(next)
            })
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// `min_functions`: rarity means nothing in a small tree, so a caller that
/// indexes one folder gets no matches rather than bad ones.
pub fn find(functions: &[Candidate], bugs: &[Bug], min_functions: usize) -> Vec<Resemblance> {
    if functions.len() < min_functions || bugs.is_empty() {
        return Vec::new();
    }
    let mut per_advisory: HashMap<&str, usize> = HashMap::new();
    for bug in bugs {
        *per_advisory.entry(&bug.advisory).or_default() += 1;
    }
    let mut tokens = Tokens::default();
    let bug_sets: Vec<Vec<u32>> = bugs
        .iter()
        .map(|b| tokens.set(&b.calls_before, &b.shape_before, &b.features_before))
        .collect();
    // Only tokens of a past bug need a column. The length of a function's
    // vector still covers all its tokens.
    let wanted = tokens.0.len() as u32;
    let sets: Vec<Vec<u32>> = functions
        .iter()
        .map(|f| tokens.set(&f.calls, &f.shape, &f.features))
        .collect();

    let mut seen_in = vec![0u32; tokens.0.len()];
    for &t in sets.iter().flatten() {
        seen_in[t as usize] += 1;
    }
    let mut weight = vec![0f64; tokens.0.len()];
    for (token, &t) in &tokens.0 {
        let n = seen_in[t as usize];
        if n > 0 {
            weight[t as usize] =
                token.weight() * (1.0 + functions.len() as f64 / f64::from(n)).ln();
        }
    }
    let length = |set: &[u32]| {
        let sum: f64 = set.iter().map(|&t| weight[t as usize].powi(2)).sum();
        if sum > 0.0 {
            sum.sqrt()
        } else {
            1.0
        }
    };
    let mut columns: Vec<Vec<(u32, f64)>> = vec![Vec::new(); wanted as usize];
    for (i, set) in sets.iter().enumerate() {
        let len = length(set);
        for &t in set.iter().take_while(|&&t| t < wanted) {
            columns[t as usize].push((i as u32, weight[t as usize] / len));
        }
    }

    let mut at: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
    for (i, f) in functions.iter().enumerate() {
        at.entry((&f.path, &f.name)).or_default().push(i);
    }
    let mut fixed: HashMap<&str, HashSet<usize>> = HashMap::new();
    for bug in bugs {
        if let Some(here) = at.get(&(bug.path.as_str(), bug.name.as_str())) {
            fixed.entry(&bug.advisory).or_default().extend(here);
        }
    }

    (0..bugs.len())
        .into_par_iter()
        .filter(|&b| per_advisory[bugs[b].advisory.as_str()] <= SWEEP)
        .filter(|&b| bug_sets[b].len() >= MIN_TOKENS)
        .flat_map_iter(|b| {
            let bug = &bugs[b];
            let len = length(&bug_sets[b]);
            let mut score: HashMap<u32, f64> = HashMap::new();
            for &t in &bug_sets[b] {
                let w = weight[t as usize] / len;
                for &(i, v) in &columns[t as usize] {
                    *score.entry(i).or_default() += w * v;
                }
            }
            // Rounding first keeps ties, and so the choice, the same everywhere.
            let mut ranked: Vec<(u32, f64)> = score
                .into_iter()
                .map(|(i, s)| (i, (s * 1e6).round() / 1e6))
                .filter(|&(_, s)| s >= MIN_SCORE)
                .collect();
            ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            ranked.truncate(TOP * 6);

            let before: BTreeSet<&String> = bug.calls_before.iter().collect();
            let added: BTreeSet<&String> = bug
                .calls_after
                .iter()
                .filter(|c| !before.contains(c))
                .collect();
            let already_fixed = fixed.get(bug.advisory.as_str());
            let mut out = Vec::new();
            for (i, score) in ranked {
                let i = i as usize;
                let f = &functions[i];
                // Leave out code this advisory already fixed and helpers its
                // fix introduced.
                if out.len() >= TOP
                    || already_fixed.is_some_and(|s| s.contains(&i))
                    || added.contains(&f.name)
                    || sets[i].len() < MIN_TOKENS
                {
                    continue;
                }
                let calls: HashSet<&String> = f.calls.iter().collect();
                let features: HashSet<&String> = f.features.iter().collect();
                let mut shared_calls: Vec<String> = before
                    .iter()
                    .filter(|c| calls.contains(**c))
                    .map(|c| (*c).clone())
                    .collect();
                // The same shape alone is not evidence.
                if shared_calls.is_empty() && f.name != bug.name {
                    continue;
                }
                shared_calls.truncate(40);
                let shared_features: BTreeSet<&String> = bug
                    .features_before
                    .iter()
                    .filter(|x| features.contains(x))
                    .collect();
                out.push(Resemblance {
                    function: i,
                    bug: b,
                    score: (score * 1e4).round() / 1e4,
                    same_name: f.name == bug.name,
                    missing_guards: added
                        .iter()
                        .filter(|c| !calls.contains(**c))
                        .map(|c| (*c).clone())
                        .collect(),
                    shared_calls,
                    shared_features: shared_features.into_iter().cloned().collect(),
                });
            }
            out
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn finds_the_twin_and_names_the_missing_check() {
        let shape = [1, 2, 3, 4, 5, 6, 7];
        let mut functions: Vec<Candidate> = (0..40u32)
            .map(|i| Candidate {
                path: format!("f{i}.c"),
                name: format!("other{i}"),
                calls: words("printf common"),
                shape: (0..9).map(|k| 1000 + i * 10 + k).collect(),
                features: vec![],
            })
            .collect();
        let like = |path: &str, name: &str, calls: &str| Candidate {
            path: path.into(),
            name: name.into(),
            calls: words(calls),
            shape: shape.to_vec(),
            features: words("unbounded"),
        };
        functions.push(like("twin.c", "twin", "copyin common"));
        functions.push(like("bug.c", "fixed", "copyin common check_len"));
        functions.push(like("new.c", "check_len", "copyin common"));
        let bugs = [Bug {
            advisory: "SA-1".into(),
            path: "bug.c".into(),
            name: "fixed".into(),
            calls_before: words("copyin common"),
            calls_after: words("copyin common check_len"),
            shape_before: shape.to_vec(),
            features_before: words("unbounded"),
            ..Bug::default()
        }];
        let found = find(&functions, &bugs, 0);
        let names: Vec<_> = found.iter().map(|r| &functions[r.function].name).collect();
        assert_eq!(names, ["twin"], "not the fixed one, not the new helper");
        assert_eq!(found[0].missing_guards, ["check_len"]);
        assert_eq!(found[0].shared_features, ["unbounded"]);
        assert!(find(&functions, &bugs, 1000).is_empty(), "tree too small");
    }
}
