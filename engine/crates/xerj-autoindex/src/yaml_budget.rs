//! A node budget for parsing untrusted YAML (#3157).
//!
//! `serde_yaml` 0.9 materialises every alias as a full deep copy: replaying an
//! anchored subtree into a fresh `Value` for each `*reference`. Its only
//! guards are a nesting depth of 128 and `jumps <= events * 100`, and those
//! bound alias *jumps*, not the nodes a jump replays. A 7 KB file of nine
//! anchored flow sequences, each holding 100 references to the previous one,
//! was reported to reach 17.85 GiB RSS before the guard tripped (#3157). The
//! sniffer parses every crawled file before any size gate, so a handful of
//! such files OOM-kills the indexer.
//!
//! [`budgeted`] wraps the `Deserializer` handed to `serde_yaml`, so every node
//! it is asked for — literal or replayed from an alias — is charged to a
//! [`NodeBudget`] *before* the visitor builds it. The first node past the
//! budget fails the parse with an ordinary deserialization error, so no
//! `Value` larger than the budget is ever built and the work done is bounded
//! by it too. Callers treat that error exactly as they already treat a YAML
//! syntax error: not YAML in the sniffer, junk in the extractors, no
//! frontmatter in the text extractor.
//!
//! The wrapper sits between `serde_yaml` and the `Value` visitor and changes
//! nothing about what that visitor builds, so a document inside the budget
//! parses to exactly the `Value` `serde_yaml::from_str` returns — duplicate-key
//! errors, tags and number handling included. That is what lets the sniffer's
//! "does this body parse as a YAML stream" test (#587 item 2, #1142) keep its
//! meaning.
//!
//! ## What a node is
//!
//! Every value a visitor is handed counts once: a scalar, a sequence, a
//! mapping, a tagged value, a mapping key. An alias counts as the node it
//! names *plus* everything beneath it, because that is what `serde_yaml`
//! replays. A tag is a node of its own wrapped around the value it tags.
//!
//! ## Sizing
//!
//! [`NodeBudget::new`] is the flat [`YAML_MAX_EXPANDED_NODES`] (100,000) for
//! text that is small by construction — the 8 KiB sniff prefix, a frontmatter
//! block of at most 64 KiB. #3157 estimates a `Value` node at roughly 100
//! bytes, which bounds the transient memory of one hostile parse to 10 to
//! 20 MB. The prefix of a sniffed file holds about 4,000 literal nodes at most,
//! and 100,000 nodes need at least 200 KB of maximally dense YAML.
//!
//! Whole-file inputs (a YAML file, a Unity document or `.meta`, up to 16 MiB)
//! legitimately hold far more than 100,000 literal nodes: a multi-megabyte
//! Kubernetes dump or a Unity `AnimationClip`, whose 16 MiB cap `unity.rs`
//! keeps *because* a lower one junked real clips. [`NodeBudget::for_input`]
//! therefore allows one node per input byte on top of the flat budget. Text of
//! `n` bytes spells at most about `n` nodes on its own, so only expansion
//! *beyond* the text is charged to the 100,000. The sum is capped at
//! [`YAML_MAX_EXPANDED_NODES_CEILING`] nodes, so that padding a bomb with
//! comments cannot buy an unbounded allowance.

use serde::de::{
    self, DeserializeSeed, Deserializer, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde::Deserialize as _;
use std::cell::Cell;
use std::fmt;

/// Expanded nodes one parse of small, bounded text may build (#3157).
pub(crate) const YAML_MAX_EXPANDED_NODES: usize = 100_000;

/// The most nodes any budget allows, however large the input. At the ~100
/// bytes a node costs that is about 400 MB of `serde_yaml::Value`, above the
/// roughly 3 million nodes a 16 MiB document shaped like a Unity animation
/// curve spells, and well below what a padded bomb could otherwise claim.
pub(crate) const YAML_MAX_EXPANDED_NODES_CEILING: usize = 4_000_000;

const OVER_BUDGET: &str = "YAML expanded node budget exceeded";

/// Nodes still available to one parse, shared across every document of a
/// stream that is handed the same budget.
pub(crate) struct NodeBudget {
    remaining: Cell<usize>,
    exceeded: Cell<bool>,
}

impl NodeBudget {
    /// The flat [`YAML_MAX_EXPANDED_NODES`], for input small by construction.
    pub(crate) fn new() -> Self {
        Self::with_limit(YAML_MAX_EXPANDED_NODES)
    }

    /// The flat budget plus one node per byte of `len`, capped at
    /// [`YAML_MAX_EXPANDED_NODES_CEILING`], for a whole file or document.
    pub(crate) fn for_input(len: usize) -> Self {
        Self::with_limit(
            len.saturating_add(YAML_MAX_EXPANDED_NODES)
                .min(YAML_MAX_EXPANDED_NODES_CEILING),
        )
    }

    fn with_limit(limit: usize) -> Self {
        Self {
            remaining: Cell::new(limit),
            exceeded: Cell::new(false),
        }
    }

    /// Whether a parse sharing this budget was stopped for running out of it,
    /// as opposed to failing on a YAML syntax error.
    #[cfg(test)]
    pub(crate) fn exceeded(&self) -> bool {
        self.exceeded.get()
    }

    fn charge<E: de::Error>(&self) -> Result<(), E> {
        match self.remaining.get().checked_sub(1) {
            Some(left) => {
                self.remaining.set(left);
                Ok(())
            }
            None => {
                self.exceeded.set(true);
                Err(E::custom(OVER_BUDGET))
            }
        }
    }
}

/// `de` with every node it yields charged to `budget`. Deserialise through
/// the result, not through `de`, to bound the parse.
pub(crate) fn budgeted<D>(de: D, budget: &NodeBudget) -> Budgeted<'_, D> {
    Budgeted { inner: de, budget }
}

/// One YAML document of a multi-document stream as a `Value`, within `budget`.
pub(crate) fn document_value(
    de: serde_yaml::Deserializer<'_>,
    budget: &NodeBudget,
) -> Result<serde_yaml::Value, serde_yaml::Error> {
    serde_yaml::Value::deserialize(budgeted(de, budget))
}

/// `serde_yaml::from_str::<Value>(text)` within `budget`: a single document,
/// and an error for a stream of several.
pub(crate) fn value_from_str(
    text: &str,
    budget: &NodeBudget,
) -> Result<serde_yaml::Value, serde_yaml::Error> {
    document_value(serde_yaml::Deserializer::from_str(text), budget)
}

pub(crate) struct Budgeted<'b, D> {
    inner: D,
    budget: &'b NodeBudget,
}

/// Every `deserialize_*` hint forwards to `deserialize_any`, including
/// `ignored_any`, which `serde_yaml` would otherwise answer by skipping an
/// alias without replaying it: the replay is the cost being counted.
impl<'de, D: Deserializer<'de>> Deserializer<'de> for Budgeted<'_, D> {
    type Error = D::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        self.budget.charge::<D::Error>()?;
        self.inner.deserialize_any(Counting {
            inner: visitor,
            budget: self.budget,
        })
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

/// Hands the wrapped visitor everything `serde_yaml` yields, with the
/// deserializers of every child node wrapped in [`Budgeted`] on the way.
struct Counting<'b, V> {
    inner: V,
    budget: &'b NodeBudget,
}

macro_rules! forward_scalars {
    ($($method:ident($ty:ty))*) => {$(
        fn $method<E: de::Error>(self, v: $ty) -> Result<Self::Value, E> {
            self.inner.$method(v)
        }
    )*};
}

impl<'de, V: Visitor<'de>> Visitor<'de> for Counting<'_, V> {
    type Value = V::Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.inner.expecting(f)
    }

    forward_scalars! {
        visit_bool(bool)
        visit_i8(i8) visit_i16(i16) visit_i32(i32) visit_i64(i64) visit_i128(i128)
        visit_u8(u8) visit_u16(u16) visit_u32(u32) visit_u64(u64) visit_u128(u128)
        visit_f32(f32) visit_f64(f64) visit_char(char)
        visit_str(&str) visit_borrowed_str(&'de str) visit_string(String)
        visit_bytes(&[u8]) visit_borrowed_bytes(&'de [u8]) visit_byte_buf(Vec<u8>)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_none()
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        self.inner.visit_some(budgeted(de, self.budget))
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, de: D) -> Result<Self::Value, D::Error> {
        self.inner.visit_newtype_struct(budgeted(de, self.budget))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_seq(CountingSeq {
            inner: seq,
            budget: self.budget,
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_map(CountingMap {
            inner: map,
            budget: self.budget,
        })
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
        self.inner.visit_enum(CountingEnum {
            inner: data,
            budget: self.budget,
        })
    }
}

struct Seed<'b, S> {
    inner: S,
    budget: &'b NodeBudget,
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for Seed<'_, S> {
    type Value = S::Value;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<S::Value, D::Error> {
        self.inner.deserialize(budgeted(de, self.budget))
    }
}

struct CountingSeq<'b, A> {
    inner: A,
    budget: &'b NodeBudget,
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for CountingSeq<'_, A> {
    type Error = A::Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, A::Error> {
        self.inner.next_element_seed(Seed {
            inner: seed,
            budget: self.budget,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct CountingMap<'b, A> {
    inner: A,
    budget: &'b NodeBudget,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for CountingMap<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        self.inner.next_key_seed(Seed {
            inner: seed,
            budget: self.budget,
        })
    }

    fn next_value_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<T::Value, A::Error> {
        self.inner.next_value_seed(Seed {
            inner: seed,
            budget: self.budget,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct CountingEnum<'b, A> {
    inner: A,
    budget: &'b NodeBudget,
}

impl<'de, 'b, A: EnumAccess<'de>> EnumAccess<'de> for CountingEnum<'b, A> {
    type Error = A::Error;
    type Variant = CountingVariant<'b, A::Variant>;

    fn variant_seed<V: DeserializeSeed<'de>>(
        self,
        seed: V,
    ) -> Result<(V::Value, Self::Variant), A::Error> {
        let (tag, variant) = self.inner.variant_seed(seed)?;
        Ok((
            tag,
            CountingVariant {
                inner: variant,
                budget: self.budget,
            },
        ))
    }
}

struct CountingVariant<'b, A> {
    inner: A,
    budget: &'b NodeBudget,
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for CountingVariant<'_, A> {
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), A::Error> {
        self.inner.unit_variant()
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, A::Error> {
        self.inner.newtype_variant_seed(Seed {
            inner: seed,
            budget: self.budget,
        })
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, A::Error> {
        self.inner.tuple_variant(
            len,
            Counting {
                inner: visitor,
                budget: self.budget,
            },
        )
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, A::Error> {
        self.inner.struct_variant(
            fields,
            Counting {
                inner: visitor,
                budget: self.budget,
            },
        )
    }
}

/// The #3157 reproduction shape, shared by every call site's regression test.
#[cfg(test)]
pub(crate) mod fixtures {
    /// Nine anchored flow sequences on top-level keys: `a0` holds 1,000 plain
    /// scalars and each later anchor holds 100 references to the one before,
    /// so `a8` alone expands to 1,000 * 100^8 nodes. Twelve comment lines
    /// outnumber the nine anchor lines, so the sniffer's line-shape gate
    /// (`yaml_like_count(body) * 2 < body.len()`) lets the body through to the
    /// parse tier. About 7 KB.
    pub(crate) fn alias_bomb_body() -> String {
        let mut body = "# c\n".repeat(12);
        let scalars = vec!["x"; 1000].join(", ");
        body.push_str(&format!("a0: &a0 [{scalars}]\n"));
        for i in 1..9 {
            let refs = vec![format!("*a{}", i - 1); 100].join(", ");
            body.push_str(&format!("a{i}: &a{i} [{refs}]\n"));
        }
        body
    }

    /// A frontmatter-shaped file whose second document is the bomb.
    pub(crate) fn alias_bomb_file() -> String {
        format!("---\nk: v\n---\n{}", alias_bomb_body())
    }

    /// A frontmatter block that is the bomb, as a prose file carries it.
    pub(crate) fn alias_bomb_frontmatter() -> String {
        format!("---\n{}---\n# Title\n\nBody text.\n", alias_bomb_body())
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use std::time::{Duration, Instant};

    /// Each parse of a document inside the budget must build the `Value`
    /// `serde_yaml::from_str` builds, errors included: the sniffer's
    /// "does this parse" test rests on it.
    #[test]
    fn a_document_within_budget_parses_exactly_as_serde_yaml_does() {
        let docs = [
            "",
            "# only a comment\n",
            "a: 1\nb: [1, 2.5, true, null, ~, 'x', \"y\"]\nc: {d: e, f: [g]}\n",
            "- 1\n- 18446744073709551616\n- -9223372036854775809\n- 0x1F\n- .inf\n",
            "base: &b {x: 1, y: 2}\nuse: {<<: *b, z: 3}\nagain: *b\n",
            "tagged: !custom {a: 1}\nscalar: !!str 12\nseq: !t [1, 2]\nbin: !!binary aGk=\n",
            "plain scalar\n",
            "a: 1\na: 2\n",
            "- [ ] task\n",
            "a: 1\n---\nb: 2\n",
            "? [x, y]\n: complex key\n",
            "k: |\n  block\n  scalar\n",
        ];
        for doc in docs {
            let budget = NodeBudget::for_input(doc.len());
            let ours = value_from_str(doc, &budget);
            let theirs = serde_yaml::from_str::<serde_yaml::Value>(doc);
            match (ours, theirs) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "value differs for {doc:?}"),
                (Err(a), Err(b)) => {
                    assert!(!budget.exceeded(), "a syntax error is not over-budget");
                    assert_eq!(a.to_string(), b.to_string(), "error differs for {doc:?}");
                }
                (a, b) => panic!("outcome differs for {doc:?}: {a:?} vs {b:?}"),
            }
        }
    }

    #[test]
    fn multi_document_streams_share_one_budget_and_iterate_as_before() {
        let text = "a: 1\n---\nb: 2\n---\nc: 3\n";
        let budget = NodeBudget::new();
        let docs: Vec<_> = serde_yaml::Deserializer::from_str(text)
            .map(|de| document_value(de, &budget).unwrap())
            .collect();
        assert_eq!(docs.len(), 3);
        assert!(docs.iter().all(serde_yaml::Value::is_mapping));
    }

    /// The budget boundary is exact, and a root counts as a node: a flow
    /// sequence of four scalars is five.
    #[test]
    fn the_budget_boundary_is_exact() {
        let seq = "[a, b, c, d]";
        assert!(value_from_str(seq, &NodeBudget::with_limit(5)).is_ok());
        let tight = NodeBudget::with_limit(4);
        let err = value_from_str(seq, &tight).unwrap_err();
        assert!(tight.exceeded());
        assert!(err.to_string().contains(OVER_BUDGET), "{err}");
    }

    /// `serde_yaml` replays an anchored subtree through the visitor for every
    /// alias, so one anchor of ten scalars referenced ten times costs ten
    /// replays, not ten references. Map of 2 keys (2), the anchored sequence
    /// (1 + 10), and a second sequence of ten aliases (1 + 10 * (1 + 10)).
    #[test]
    fn an_alias_is_charged_as_the_nodes_it_expands_to() {
        let refs = ["*a"; 10].join(", ");
        let text = format!("a: &a [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]\nb: [{refs}]\n");
        let expanded = 1 + 1 + 11 + 1 + 1 + 10 * 11;
        assert!(value_from_str(&text, &NodeBudget::with_limit(expanded)).is_ok());
        let tight = NodeBudget::with_limit(expanded - 1);
        assert!(value_from_str(&text, &tight).is_err());
        assert!(tight.exceeded());
    }

    #[test]
    fn a_tag_is_a_node_around_the_node_it_tags() {
        // Map (1), key (1), tagged value (1) around its scalar (1).
        assert!(value_from_str("a: !foo bar", &NodeBudget::with_limit(4)).is_ok());
        assert!(value_from_str("a: !foo bar", &NodeBudget::with_limit(3)).is_err());
    }

    #[test]
    fn a_syntax_error_is_not_reported_as_over_budget() {
        let budget = NodeBudget::new();
        assert!(value_from_str("- [ ] task\n- [ ] task\n", &budget).is_err());
        assert!(!budget.exceeded());
    }

    #[test]
    fn the_input_sized_budget_is_floored_and_capped() {
        assert_eq!(NodeBudget::new().remaining.get(), YAML_MAX_EXPANDED_NODES);
        assert_eq!(
            NodeBudget::for_input(0).remaining.get(),
            YAML_MAX_EXPANDED_NODES
        );
        assert_eq!(
            NodeBudget::for_input(1 << 20).remaining.get(),
            (1 << 20) + YAML_MAX_EXPANDED_NODES
        );
        assert_eq!(
            NodeBudget::for_input(16 << 20).remaining.get(),
            YAML_MAX_EXPANDED_NODES_CEILING
        );
        assert_eq!(
            NodeBudget::for_input(usize::MAX).remaining.get(),
            YAML_MAX_EXPANDED_NODES_CEILING
        );
    }

    #[test]
    fn the_reproduction_shape_is_the_one_in_the_issue() {
        let file = alias_bomb_file();
        assert!(
            (6_500..8_000).contains(&file.len()),
            "{} bytes, the issue's shape is about 7 KB",
            file.len()
        );
        assert_eq!(
            alias_bomb_body().lines().filter(|l| *l == "# c").count(),
            12
        );
        assert_eq!(
            alias_bomb_body()
                .lines()
                .filter(|l| l.starts_with('a'))
                .count(),
            9
        );
    }

    /// The bomb stops at the budget in a few milliseconds instead of
    /// expanding to gigabytes; the wall-clock bound is deliberately loose so a
    /// debug build on a loaded CI runner cannot flake, and is still two orders
    /// of magnitude under the 24 s the unguarded parse takes before it dies.
    #[test]
    fn the_alias_bomb_is_stopped_at_the_budget() {
        let body = alias_bomb_body();
        let budget = NodeBudget::new();
        let started = Instant::now();
        let result = value_from_str(&body, &budget);
        let elapsed = started.elapsed();
        assert!(result.is_err());
        assert!(
            budget.exceeded(),
            "stopped by the budget, not by a syntax error"
        );
        assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
    }
}
