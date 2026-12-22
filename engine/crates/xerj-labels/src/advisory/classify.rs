//! Assigns one bug class to an advisory. The keywords and weights live in the rules file, not here.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Map, Number, Value};

use super::pytext::{collapse, format_g, prefix, round, translate};
use super::Advisory;

/// At most this many reasons and scores are reported.
const SHOWN: usize = 4;

#[derive(Deserialize)]
struct RawRules {
    field_weight: HashMap<String, Number>,
    classes: Vec<String>,
    tie_break: Vec<String>,
    minimum_score: f64,
    rules: Vec<RawRule>,
    #[serde(default)]
    guard_rules: Vec<RawGuardRule>,
    #[serde(default)]
    overrides: HashMap<String, Override>,
}

#[derive(Deserialize)]
struct RawRule {
    class: String,
    weight: Number,
    fields: Vec<String>,
    pattern: String,
}

#[derive(Deserialize)]
struct RawGuardRule {
    guard: String,
    class: String,
    weight: Number,
}

/// An advisory a reviewer read and classified by hand.
#[derive(Deserialize)]
struct Override {
    class: String,
    why: String,
}

/// A score remembers whether it is whole-numbered by construction, because JSON shows the difference (`4` or `4.0`).
#[derive(Clone, Copy, Debug)]
struct Score {
    value: f64,
    integer: bool,
}

impl Score {
    const ZERO: Score = Score {
        value: 0.0,
        integer: true,
    };

    fn new(n: &Number) -> Score {
        Score {
            value: n.as_f64().unwrap_or(0.0),
            integer: !n.is_f64(),
        }
    }

    fn add(&mut self, other: Score) {
        self.value += other.value;
        self.integer &= other.integer;
    }

    fn times(self, other: Score) -> Score {
        Score {
            value: self.value * other.value,
            integer: self.integer && other.integer,
        }
    }

    fn to_json(self) -> Value {
        if self.integer {
            json!(self.value as i64)
        } else {
            json!(round(self.value, 1))
        }
    }
}

struct Rule {
    class: usize,
    /// (field, rule weight x field weight)
    fields: Vec<(Field, Score)>,
    pattern: fancy_regex::Regex,
}

struct GuardRule {
    guard: String,
    class: usize,
    weight: Score,
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Title,
    Problem,
    Impact,
}

impl Field {
    const ALL: [Field; 3] = [Field::Title, Field::Problem, Field::Impact];

    fn name(self) -> &'static str {
        match self {
            Field::Title => "title",
            Field::Problem => "problem",
            Field::Impact => "impact",
        }
    }
}

/// Compiled classification rules.
pub struct ClassRules {
    classes: Vec<String>,
    /// Rank of each class when scores are equal; lower wins.
    rank: Vec<usize>,
    minimum_score: f64,
    rules: Vec<Rule>,
    guard_rules: Vec<GuardRule>,
    overrides: HashMap<String, Override>,
}

/// The class of an advisory, with the evidence for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Classification {
    pub class: String,
    pub why: String,
    /// Best scores first.
    pub scores: Map<String, Value>,
}

impl ClassRules {
    pub fn from_value(rules: &Value) -> Result<ClassRules> {
        let raw = RawRules::deserialize(rules).context("bug class rules")?;
        let class_index = |name: &str| {
            raw.classes
                .iter()
                .position(|c| c == name)
                .with_context(|| format!("unknown class in rules: {name}"))
        };
        for class in &raw.classes {
            ensure!(
                raw.tie_break.contains(class),
                "class {class} is missing from tie_break"
            );
        }
        let rank = raw
            .classes
            .iter()
            .map(|c| {
                raw.tie_break
                    .iter()
                    .position(|t| t == c)
                    .unwrap_or(usize::MAX)
            })
            .collect();
        let mut rules = Vec::with_capacity(raw.rules.len());
        for r in &raw.rules {
            let weight = Score::new(&r.weight);
            let mut fields = Vec::new();
            for name in &r.fields {
                let field = Field::ALL
                    .into_iter()
                    .find(|f| f.name() == name)
                    .with_context(|| format!("unknown field in rules: {name}"))?;
                let factor = raw
                    .field_weight
                    .get(name)
                    .with_context(|| format!("no field_weight for {name}"))?;
                fields.push((field, weight.times(Score::new(factor))));
            }
            rules.push(Rule {
                class: class_index(&r.class)?,
                fields,
                pattern: fancy_regex::RegexBuilder::new(&translate(&r.pattern))
                    .case_insensitive(true)
                    // Unicode word classes under bounded repeats compile to large automata.
                    .delegate_size_limit(64 << 20)
                    .build()
                    .with_context(|| format!("pattern {:?}", r.pattern))?,
            });
        }
        let mut guard_rules = Vec::with_capacity(raw.guard_rules.len());
        for g in &raw.guard_rules {
            guard_rules.push(GuardRule {
                guard: g.guard.clone(),
                class: class_index(&g.class)?,
                weight: Score::new(&g.weight),
            });
        }
        for o in raw.overrides.values() {
            class_index(&o.class)?;
        }
        Ok(ClassRules {
            rank,
            minimum_score: raw.minimum_score,
            rules,
            guard_rules,
            overrides: raw.overrides,
            classes: raw.classes,
        })
    }

    pub fn classes(&self) -> &[String] {
        &self.classes
    }

    /// `guards` lists the kinds of guard the fix added (`FunctionChange::guard_kinds`): weak evidence next to the text.
    pub fn classify<'g>(
        &self,
        adv: &Advisory,
        guards: impl IntoIterator<Item = &'g str>,
    ) -> Classification {
        let plain = |class: &str, why: String| Classification {
            class: class.into(),
            why,
            scores: Map::new(),
        };
        if let Some(o) = self.overrides.get(&adv.id) {
            return plain(&o.class, format!("override: {}", o.why));
        }
        struct Hit<'a> {
            weight: f64,
            field: &'a str,
            text: String,
        }
        let mut found: BTreeMap<usize, (Score, Vec<Hit>)> = BTreeMap::new();
        let mut hit = |class, weight: Score, field, text| {
            let (score, hits) = found.entry(class).or_insert((Score::ZERO, Vec::new()));
            score.add(weight);
            hits.push(Hit {
                weight: weight.value,
                field,
                text,
            });
        };
        let texts = [&adv.title, &adv.problem, &adv.impact].map(|t| collapse(t));
        for rule in &self.rules {
            for &(field, weight) in &rule.fields {
                // An error means the pattern gave up on backtracking: hostile text, no evidence.
                if let Ok(Some(m)) = rule.pattern.find(&texts[field as usize]) {
                    hit(
                        rule.class,
                        weight,
                        field.name(),
                        prefix(m.as_str(), 90).to_owned(),
                    );
                }
            }
        }
        let guards: Vec<&str> = guards.into_iter().collect();
        for g in &self.guard_rules {
            if guards.contains(&g.guard.as_str()) {
                hit(g.class, g.weight, "fix", format!("added {}", g.guard));
            }
        }

        // Rounding hides differences that come only from the order of floating-point additions.
        let order = |c: usize, s: Score| {
            (
                Reverse((round(s.value, 3) * 1000.0).round() as i64),
                self.rank[c],
            )
        };
        let Some((&best, (score, hits))) = found.iter().min_by_key(|(&c, (s, _))| order(c, *s))
        else {
            return plain("other", "no rule matched".into());
        };
        let class = &self.classes[best];
        if score.value < self.minimum_score {
            let score = format_g(score.value);
            return plain(
                "other",
                format!("best score {score} for {class} is below the minimum"),
            );
        }
        let mut hits: Vec<&Hit> = hits.iter().collect();
        hits.sort_by(|a, b| {
            b.weight
                .total_cmp(&a.weight)
                .then_with(|| (a.field, &a.text).cmp(&(b.field, &b.text)))
        });
        let why: Vec<String> = hits
            .iter()
            .take(SHOWN)
            .map(|h| format!("{}: \"{}\"", h.field, h.text))
            .collect();
        let mut scores: Vec<(&str, Score)> = found
            .iter()
            .map(|(&c, (s, _))| (self.classes[c].as_str(), *s))
            .collect();
        scores.sort_by(|a, b| b.1.value.total_cmp(&a.1.value).then_with(|| a.0.cmp(b.0)));
        Classification {
            class: class.clone(),
            why: why.join("; "),
            scores: scores
                .into_iter()
                .take(SHOWN)
                .map(|(c, s)| (c.to_owned(), s.to_json()))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> ClassRules {
        ClassRules::from_value(&json!({
            "field_weight": {"title": 2.0, "problem": 1.5, "impact": 0.4},
            "classes": ["race", "leak", "priv", "other"],
            "tie_break": ["leak", "race", "priv", "other"],
            "minimum_score": 3.5,
            "rules": [
                {"class": "race", "weight": 3, "fields": ["title", "problem"], "pattern": "\\braces?\\b(?! track)"},
                {"class": "leak", "weight": 3, "fields": ["title", "impact"], "pattern": "leak\\w*"}
            ],
            "guard_rules": [{"guard": "priv-check", "class": "priv", "weight": 4},
                            {"guard": "locking", "class": "race", "weight": 2}],
            "overrides": {"SA-01:01.x": {"class": "leak", "why": "read by hand"}}
        }))
        .unwrap()
    }

    fn adv(title: &str, problem: &str, impact: &str) -> Advisory {
        Advisory {
            title: title.into(),
            problem: problem.into(),
            impact: impact.into(),
            ..Advisory::default()
        }
    }

    #[test]
    fn weights_ties_and_minimum() {
        let r = rules();
        let c = r.classify(&adv("A race and\n a LEAKage", "", ""), []);
        assert_eq!(
            (c.class.as_str(), c.why.as_str()),
            ("leak", "title: \"LEAKage\"")
        );
        assert_eq!(Value::Object(c.scores), json!({"leak": 6.0, "race": 6.0}));
        let c = r.classify(&adv("race track", "", "leaks"), []);
        assert_eq!(c.why, "best score 1.2 for leak is below the minimum");
        assert_eq!(r.classify(&adv("", "", ""), []).why, "no rule matched");
    }

    #[test]
    fn guards_are_evidence_and_keep_integer_scores() {
        let c = rules().classify(&adv("", "", ""), ["priv-check", "locking"]);
        assert_eq!(c.class, "priv");
        assert_eq!(
            serde_json::to_string(&c.scores).unwrap(),
            r#"{"priv":4,"race":2}"#
        );
    }

    #[test]
    fn overrides_win() {
        let a = Advisory {
            id: "SA-01:01.x".into(),
            ..adv("race", "", "")
        };
        let c = rules().classify(&a, []);
        assert_eq!(
            (c.class.as_str(), c.why.as_str(), c.scores.len()),
            ("leak", "override: read by hand", 0)
        );
    }
}
