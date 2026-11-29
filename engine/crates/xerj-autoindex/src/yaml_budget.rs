//! A node budget for YAML parsed from untrusted files.
//!
//! `serde_yaml::Value` materialises every alias as a full deep copy, and
//! the only guards serde_yaml 0.9.34 ships are nesting depth 128 and a
//! jump count of 100 times the event count. The jump guard bounds alias
//! jumps, not expanded nodes: each jump replays a whole anchored subtree,
//! so a 7,351 byte alias bomb expands to 17.85 GiB RSS (#3157). Count the
//! expanded nodes with a visitor that aborts past a budget, before any
//! `Value` is built, and treat an over-budget stream the way each call
//! site already treats a parse error. The budget scales with the input
//! size (see [`yaml_node_budget`]): a large ordinary file gets headroom,
//! a small input that expands hugely does not. Node count alone does not
//! bound memory (a few aliases of one long string are few nodes but many
//! owned copies), so scalar, key and tag bytes are charged against a
//! byte budget that also scales with the input (see
//! [`yaml_scalar_byte_budget`]).

use serde::de::{DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor};
use std::cell::Cell;
use std::fmt;
use std::rc::Rc;

/// Floor for the node budget: the smallest budget any stream gets, so a
/// small input that expands hugely is still rejected at the same place.
/// A 7,351 byte alias bomb expands past this long before the counting
/// visitor has done any real work, and the count aborts before any
/// `Value` is built.
pub const YAML_NODE_BUDGET: usize = 100_000;

/// One expanded node per this many input bytes. Ordinary YAML carries at
/// most about one node per 2 bytes (a node needs at least a key or scalar
/// plus its punctuation, and the record-style files the extractor sees
/// run closer to one node per 5 bytes), so a stream that needs more nodes
/// than half its bytes is almost always expanding aliases. A few legal
/// but unusual shapes are denser: a flow mapping of bare keys with
/// implicit null values (`{a,b,c}` is 7 bytes and 7 nodes) or a local
/// tag on every scalar (`!t 0,` is 5 bytes and 3 nodes). Past the floor
/// such a file is junked like a bomb; that is a deliberate trade-off.
/// Kept as a divisor so the budget stays in integer arithmetic.
const YAML_NODE_BUDGET_BYTES_PER_NODE: usize = 2;

/// Nodes added on top of the per-byte share, so a stream exactly at the
/// one-node-per-two-bytes density still fits: its enclosing collection
/// and document nodes come on top of the per-scalar share, and the
/// integer division rounds down. `[0,1,...]` with n elements and no
/// trailing newline is 2n+1 bytes and n+1 nodes, one more than len/2.
const YAML_NODE_BUDGET_SLACK: usize = 64;

/// Budget for one stream of `text`: the floor, or one node per
/// [`YAML_NODE_BUDGET_BYTES_PER_NODE`] input bytes plus
/// [`YAML_NODE_BUDGET_SLACK`], whichever is larger.
/// A large but ordinary file scales up with its size instead of being
/// junked whole: 20k list items with 4 fields each (about 1 MB, roughly
/// 180k nodes) gets a budget of about 500k, while the 7,351 byte alias
/// bomb still gets the 100,000 floor and is rejected.
///
/// The trade-off is explicit: the largest YAML the extractor reads
/// (16 MiB) now budgets about 8.4M nodes, so a file that genuinely holds
/// that many nodes may transiently materialise roughly 400 MB to 1.3 GB
/// (50 to 150 bytes per `Value` node) instead of the 10 to 20 MB the flat
/// budget capped. What the scaling still stops is the bomb shape: a large
/// expansion from a small input, which is what an alias bomb is.
pub fn yaml_node_budget(text: &str) -> usize {
    YAML_NODE_BUDGET.max(text.len() / YAML_NODE_BUDGET_BYTES_PER_NODE + YAML_NODE_BUDGET_SLACK)
}

/// Floor for the scalar byte budget (see [`yaml_scalar_byte_budget`]).
pub const YAML_SCALAR_BYTE_BUDGET: usize = 4 << 20;

/// Materialised scalar bytes allowed per input byte. Without aliases a
/// scalar's decoded text is never much longer than its source: escapes
/// shrink or grow from 2 to at most 3 bytes (`\L` is U+2028). 4x leaves
/// headroom; what can multiply materialised bytes is replay, by alias
/// copies or by a `%TAG` handle resolving to a long local prefix on every
/// use, and both are charged here.
const YAML_SCALAR_BYTES_PER_INPUT_BYTE: usize = 4;

/// Scalar byte budget for one stream of `text`: the floor, or
/// [`YAML_SCALAR_BYTES_PER_INPUT_BYTE`] per input byte, whichever is
/// larger. The node budget alone does not bound memory: one long anchored
/// scalar referenced through a few hundred aliases is a few thousand nodes
/// but as many owned `String` copies of the scalar once materialised, so a
/// 104 KB input could need about 4 GB. Every string a scalar, key or tag
/// materialises is charged here by its length.
pub fn yaml_scalar_byte_budget(text: &str) -> usize {
    YAML_SCALAR_BYTE_BUDGET.max(text.len().saturating_mul(YAML_SCALAR_BYTES_PER_INPUT_BYTE))
}

/// Outcome of counting the expanded nodes of a YAML stream without
/// materialising it.
#[derive(Debug, PartialEq, Eq)]
pub enum YamlBudgetOutcome {
    /// Every document parsed and the total expanded node count fits the
    /// budget. Carries the count.
    WithinBudget(usize),
    /// The expanded node count passed the budget, or the materialised
    /// scalar bytes passed [`yaml_scalar_byte_budget`]. The stream must be
    /// treated as hostile; callers use their existing parse-error path.
    OverBudget,
    /// The stream does not parse as YAML. Callers keep their existing
    /// error path, which may still extract the documents before the bad
    /// one.
    Invalid,
}

/// Count the expanded nodes of every document in `text`, aborting as
/// soon as the count passes `budget`. Aliases count as the nodes they
/// expand to, because `serde_yaml` replays the anchored events through
/// the visitor on every reference. A parse error anywhere reports
/// `Invalid` rather than failing the whole stream, so callers that
/// extract the good documents before a bad one keep doing so.
///
/// A stream containing an over-budget document is rejected whole, good
/// documents included: a bomb anywhere in the file marks the file
/// hostile, and the loss is recorded as junk by the caller, not hidden.
/// Per-document gating would need re-parsing from the start of the
/// stream for each document, which is itself a CPU blow-up on
/// many-document streams.
///
/// Scalar, key and tag strings are also charged by length against
/// [`yaml_scalar_byte_budget`] of `text`, so a few aliases of one long
/// string cannot pass on node count alone.
pub fn check_yaml_node_budget(text: &str, budget: usize) -> YamlBudgetOutcome {
    use serde::Deserializer as _;
    let state = Rc::new(BudgetState {
        count: Cell::new(0),
        budget,
        bytes: Cell::new(0),
        byte_budget: yaml_scalar_byte_budget(text),
        exceeded: Cell::new(false),
    });
    for de in serde_yaml::Deserializer::from_str(text) {
        let visitor = CountingVisitor {
            state: Rc::clone(&state),
        };
        if de.deserialize_any(visitor).is_err() {
            if state.exceeded.get() {
                return YamlBudgetOutcome::OverBudget;
            }
            return YamlBudgetOutcome::Invalid;
        }
    }
    YamlBudgetOutcome::WithinBudget(state.count.get())
}

struct BudgetState {
    count: Cell<usize>,
    budget: usize,
    /// Scalar bytes materialised so far, alias copies included.
    bytes: Cell<usize>,
    byte_budget: usize,
    exceeded: Cell<bool>,
}

impl BudgetState {
    /// Count one more expanded node. Past the budget, flag the stream
    /// and fail the visit so the count stops there.
    fn bump<E>(&self) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        let next = self.count.get() + 1;
        self.count.set(next);
        if next > self.budget {
            self.exceeded.set(true);
            return Err(E::custom("yaml node budget exceeded"));
        }
        Ok(())
    }

    /// Count one string or byte scalar of `len` bytes: one node, plus its
    /// length against the byte budget.
    fn bump_scalar<E>(&self, len: usize) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.bump()?;
        let next = self.bytes.get().saturating_add(len);
        self.bytes.set(next);
        if next > self.byte_budget {
            self.exceeded.set(true);
            return Err(E::custom("yaml scalar byte budget exceeded"));
        }
        Ok(())
    }
}

struct CountingVisitor {
    state: Rc<BudgetState>,
}

impl<'de> Visitor<'de> for CountingVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any YAML value")
    }

    fn visit_bool<E>(self, _value: bool) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump()
    }

    fn visit_i64<E>(self, _value: i64) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump()
    }

    fn visit_u64<E>(self, _value: u64) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump()
    }

    fn visit_i128<E>(self, _value: i128) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump()
    }

    fn visit_u128<E>(self, _value: u128) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump()
    }

    fn visit_f64<E>(self, _value: f64) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump()
    }

    fn visit_str<E>(self, value: &str) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump_scalar(value.len())
    }

    fn visit_string<E>(self, value: String) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump_scalar(value.len())
    }

    fn visit_borrowed_str<E>(self, value: &'de str) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump_scalar(value.len())
    }

    fn visit_bytes<E>(self, value: &[u8]) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump_scalar(value.len())
    }

    fn visit_byte_buf<E>(self, value: Vec<u8>) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump_scalar(value.len())
    }

    fn visit_unit<E>(self) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump()
    }

    fn visit_none<E>(self) -> Result<(), E>
    where
        E: serde::de::Error,
    {
        self.state.bump()
    }

    fn visit_seq<A>(self, mut access: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        self.state.bump()?;
        while access
            .next_element_seed(CountSeed {
                state: Rc::clone(&self.state),
            })?
            .is_some()
        {}
        Ok(())
    }

    fn visit_map<A>(self, mut access: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        self.state.bump()?;
        while access
            .next_key_seed(CountSeed {
                state: Rc::clone(&self.state),
            })?
            .is_some()
        {
            access.next_value_seed(CountSeed {
                state: Rc::clone(&self.state),
            })?;
        }
        Ok(())
    }

    fn visit_enum<A>(self, access: A) -> Result<(), A::Error>
    where
        A: EnumAccess<'de>,
    {
        self.state.bump()?;
        let (_tag, variant) = access.variant_seed(CountSeed {
            state: Rc::clone(&self.state),
        })?;
        variant.newtype_variant_seed(CountSeed { state: self.state })?;
        Ok(())
    }
}

/// Drives the counting visitor for a nested value: a sequence element, a
/// mapping key or value, or a tagged value's payload.
struct CountSeed {
    state: Rc<BudgetState>,
}

impl<'de> DeserializeSeed<'de> for CountSeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(CountingVisitor { state: self.state })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_a_small_mapping() {
        // A mapping (1) with one key (1) and one scalar value (1).
        assert_eq!(
            check_yaml_node_budget("a: 1\n", YAML_NODE_BUDGET),
            YamlBudgetOutcome::WithinBudget(3)
        );
    }

    #[test]
    fn aliases_count_as_the_nodes_they_expand_to() {
        // One anchor of 10 scalars, referenced 10 times. The top mapping
        // (1) plus the `a0` key (1), the anchor sequence (1) and its 10
        // scalars, plus the `a1` key (1), its sequence (1) and 10 expanded
        // aliases of 11 nodes each: 125 in total. A naive event count
        // would say 25.
        let text = "a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n\
                    a1: &a1 [*a0, *a0, *a0, *a0, *a0, *a0, *a0, *a0, *a0, *a0]\n";
        assert_eq!(
            check_yaml_node_budget(text, YAML_NODE_BUDGET),
            YamlBudgetOutcome::WithinBudget(125)
        );
    }

    #[test]
    fn tagged_values_count_through_the_tag() {
        // A mapping (1), the key (1), the tagged node (1), its tag (1)
        // and the scalar payload (1).
        assert_eq!(
            check_yaml_node_budget("a: !foo bar\n", YAML_NODE_BUDGET),
            YamlBudgetOutcome::WithinBudget(5)
        );
    }

    #[test]
    fn budget_boundary_is_exact() {
        // A flow sequence of 4 scalars is 5 nodes: at a budget of 5 it
        // fits, one more scalar trips it.
        assert_eq!(
            check_yaml_node_budget("[1, 1, 1, 1]", 5),
            YamlBudgetOutcome::WithinBudget(5)
        );
        assert_eq!(
            check_yaml_node_budget("[1, 1, 1, 1, 1]", 5),
            YamlBudgetOutcome::OverBudget
        );
    }

    #[test]
    fn unparseable_yaml_reports_invalid() {
        assert_eq!(
            check_yaml_node_budget(
                "# Launch checklist\n- [ ] alpha\n- [ ] beta\n",
                YAML_NODE_BUDGET
            ),
            YamlBudgetOutcome::Invalid
        );
    }

    #[test]
    fn alias_bomb_is_over_budget() {
        let mut s = String::from("---\nt: t\n---\n");
        for _ in 0..12 {
            s.push_str("# c\n");
        }
        s.push_str("a0: &a0 [");
        s.push_str(&vec!["lol"; 1000].join(","));
        s.push_str("]\n");
        for i in 1..=8usize {
            s.push_str(&format!("a{i}: &a{i} ["));
            s.push_str(&vec![format!("*a{}", i - 1); 100].join(","));
            s.push_str("]\n");
        }
        assert_eq!(s.len(), 7351, "fixture must match the reported repro size");
        // A 7,351 byte input budgets the 100,000 floor, so the bomb is
        // still rejected at the same place under the scaled rule.
        assert_eq!(
            check_yaml_node_budget(&s, yaml_node_budget(&s)),
            YamlBudgetOutcome::OverBudget
        );
    }

    /// The review's long-string bomb: padding so serde_yaml's own jump
    /// guard (events x 100) does not fire, one anchored scalar of `len`
    /// bytes, a 200-alias sequence of it, and a 200-alias sequence of that.
    /// About 40k nodes, far under the node budget, but 40k owned copies of
    /// the scalar once materialised.
    fn long_string_alias_bomb(len: usize) -> String {
        let mut s = String::from("f: [");
        s.push_str(&vec!["x"; 1000].join(","));
        s.push_str("]\n");
        s.push_str(&format!("a0: &a0 \"{}\"\n", "s".repeat(len)));
        s.push_str("a1: &a1 [");
        s.push_str(&vec!["*a0"; 200].join(","));
        s.push_str("]\na2: [");
        s.push_str(&vec!["*a1"; 200].join(","));
        s.push_str("]\n");
        s
    }

    /// FAIL-BEFORE (review of #3159): scalars cost one node whatever their
    /// length, so a 10.6 KB input that materialises about 280 MB of string
    /// copies (and a 104 KB one that needs about 4 GB) came back
    /// WithinBudget(41409). Scalar bytes are charged against a byte budget.
    #[test]
    fn long_string_alias_bomb_is_over_budget() {
        for len in [7_000usize, 100_000] {
            let s = long_string_alias_bomb(len);
            assert_eq!(
                check_yaml_node_budget(&s, yaml_node_budget(&s)),
                YamlBudgetOutcome::OverBudget,
                "a {}-byte long-string alias bomb must be over budget",
                s.len()
            );
        }
    }

    /// Long scalars without aliases materialise no more bytes than the
    /// input holds, so a large file of long strings still fits.
    #[test]
    fn long_ordinary_strings_fit_the_byte_budget() {
        let mut s = String::new();
        for i in 0..2_000usize {
            s.push_str(&format!("k{i}: \"{}\"\n", "v".repeat(4_000)));
        }
        assert!(s.len() > 8_000_000);
        assert_eq!(
            check_yaml_node_budget(&s, yaml_node_budget(&s)),
            YamlBudgetOutcome::WithinBudget(4_001)
        );
    }

    /// A `%TAG` handle expands to its full prefix on every use, with no
    /// alias involved, and a local (`!`) tag is kept as a `Value::Tagged`
    /// string: 1,000 uses of a 100 KB prefix would materialise 100 MB of
    /// tag strings from a 106 KB input. Tags are charged by their resolved
    /// length too.
    #[test]
    fn long_tag_prefix_is_over_budget() {
        let mut s = format!("%TAG !e! !{}:\n---\n[", "p".repeat(100_000));
        s.push_str(&vec!["!e!a 0"; 1000].join(","));
        s.push_str("]\n");
        assert_eq!(
            check_yaml_node_budget(&s, yaml_node_budget(&s)),
            YamlBudgetOutcome::OverBudget
        );
    }

    /// FAIL-BEFORE (review of #3159): a compact flow sequence of
    /// one-character scalars sits exactly at one node per two bytes, plus
    /// the sequence node itself. 200,000 elements with no trailing newline
    /// are 400,001 bytes and 200,001 nodes against a len/2 budget of
    /// 200,000, so an ordinary file was junked whole.
    #[test]
    fn densest_flow_sequence_fits_the_scaled_budget() {
        let s = format!("[{}]", vec!["0"; 200_000].join(","));
        assert_eq!(s.len(), 400_001);
        assert_eq!(
            check_yaml_node_budget(&s, yaml_node_budget(&s)),
            YamlBudgetOutcome::WithinBudget(200_001)
        );
    }

    #[test]
    fn budget_scales_with_input_size() {
        // Small inputs keep the floor.
        assert_eq!(yaml_node_budget("a: 1\n"), 100_000);
        assert_eq!(yaml_node_budget(&"x".repeat(199_870)), 100_000);
        // Past the floor the budget is one node per two input bytes, plus
        // the slack.
        assert_eq!(yaml_node_budget(&"x".repeat(1_000_000)), 500_064);
        assert_eq!(yaml_node_budget(&"x".repeat(16 << 20)), 8_388_672);
    }

    /// The maintainer's example: 20k list items with 4 fields each, about
    /// 1 MB. One top-level sequence (1) plus 9 nodes per item (a mapping,
    /// 4 keys, 4 scalar values): 180,001 nodes in total.
    fn large_record_yaml() -> String {
        let mut s = String::with_capacity(1_150_000);
        for i in 0..20_000usize {
            s.push_str(&format!(
                "- id: {i}\n  name: item{i}\n  flag: true\n  score: 1.5\n"
            ));
        }
        s
    }

    #[test]
    fn large_ordinary_yaml_fits_the_scaled_budget() {
        let text = large_record_yaml();
        assert!(
            (1_000_000..1_500_000).contains(&text.len()),
            "fixture must be about 1 MB, got {} bytes",
            text.len()
        );
        // The flat 100,000 budget junked this file whole.
        assert_eq!(
            check_yaml_node_budget(&text, YAML_NODE_BUDGET),
            YamlBudgetOutcome::OverBudget
        );
        // The scaled budget (one node per two bytes) lets it through.
        assert_eq!(
            check_yaml_node_budget(&text, yaml_node_budget(&text)),
            YamlBudgetOutcome::WithinBudget(180_001)
        );
    }
}
