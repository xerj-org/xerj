//! One layer file, and the stack it makes with the layers it extends.

use std::collections::{BTreeMap, HashSet};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::pattern::Pattern;

pub const LAYER_FORMAT: &str = "xerj-label-pack/1";
/// The first level of every label. A closed set keeps one vocabulary across packs.
pub const ROOTS: [&str; 12] = [
    "memory",
    "lifetime",
    "concurrency",
    "injection",
    "deserialization",
    "crypto",
    "privilege",
    "input",
    "filesystem",
    "network",
    "disclosure",
    "failure",
];
/// Keys of a `calls` entry that only the structural C analysis reads.
const ANALYSIS_KEYS: [&str; 16] = [
    "count_arg",
    "declared_at",
    "dst_arg",
    "flags_arg",
    "generated",
    "kernel_arg",
    "kind",
    "len_arg",
    "obj_arg",
    "privilege_arg",
    "roles",
    "size_arg",
    "sleep_guard",
    "src_arg",
    "user_arg",
    "cwe",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layer {
    pub format: String,
    pub slug: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extends: Vec<String>,
    /// Languages the pack labels. Replaces the parent's list, so that `cpp`
    /// can extend `c` without claiming `.c` files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
    /// Any one of these identifies the product.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detect: Vec<Detect>,
    /// Folders below the product that are not part of it (tests, bundled tools).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub classes: BTreeMap<String, Option<Class>>,
    #[serde(default)]
    pub calls: Vec<Call>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop_calls: Vec<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub analysis: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detect {
    /// Paths below the product's top folder. All must exist.
    pub all: Vec<String>,
    /// The folder below the top one that the pack covers. Empty: all of it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Class {
    pub label: String,
    pub why: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cwe: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Call {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    pub class: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub languages: Vec<String>,
    /// What must stand before the name on the call's line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qualifier: Vec<String>,
    /// Only the plain call: `eval(x)`, not `model.eval()`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bare: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_alternative: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Layer {
    pub fn parse(json: &[u8]) -> Result<Layer> {
        let layer: Layer = serde_json::from_slice(json).context("not a label pack layer")?;
        layer
            .check()
            .with_context(|| format!("layer {:?}", layer.slug))?;
        Ok(layer)
    }

    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            self.format == LAYER_FORMAT,
            "format is {:?}, this build reads {LAYER_FORMAT:?}",
            self.format
        );
        ensure!(valid_slug(&self.slug), "the slug is not a plain name");
        for (id, class) in &self.classes {
            let Some(class) = class else { continue };
            let mut levels = class.label.split('.');
            ensure!(
                ROOTS.contains(&levels.next().unwrap_or_default())
                    && levels.all(|l| {
                        !l.is_empty()
                            && l.bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    }),
                "class {id:?}: {:?} is not a label",
                class.label
            );
        }
        for call in &self.calls {
            ensure!(
                call.name.is_some() != call.pattern.is_some(),
                "a call needs a name or a pattern, not both"
            );
            if let Some(key) = call
                .extra
                .keys()
                .find(|k| !ANALYSIS_KEYS.contains(&k.as_str()))
            {
                bail!("call {:?}: unknown key {key:?}", call.key());
            }
        }
        for detect in &self.detect {
            ensure!(
                !detect.all.is_empty() && detect.all.iter().all(|m| !m.is_empty()),
                "detect needs at least one path"
            );
        }
        Ok(())
    }
}

impl Call {
    fn key(&self) -> &str {
        self.name
            .as_deref()
            .or(self.pattern.as_deref())
            .unwrap_or_default()
    }
}

pub fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
}

/// A call rule with the layer it came from.
#[derive(Debug, Clone)]
pub struct Rule {
    pub call: Call,
    pub layer: String,
}

/// A layer merged with everything it extends.
#[derive(Debug)]
pub struct Stack {
    pub slug: String,
    pub title: String,
    /// Slugs, parents first, this layer last.
    pub layers: Vec<String>,
    pub languages: Vec<String>,
    pub detect: Vec<Detect>,
    pub exclude: Vec<String>,
    pub classes: BTreeMap<String, Class>,
    pub names: BTreeMap<String, Vec<Rule>>,
    pub patterns: Vec<(Pattern, Rule)>,
    pub analysis: Map<String, Value>,
}

/// A labelled call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit<'a> {
    pub class: &'a str,
    pub label: &'a str,
    pub why: &'a str,
    pub safer: Option<&'a str>,
    pub layer: &'a str,
}

impl Stack {
    /// Merge `slug` with its ancestors. `find` returns a layer by slug.
    pub fn resolve(slug: &str, find: &dyn Fn(&str) -> Option<Layer>) -> Result<Stack> {
        let mut order = Vec::new();
        visit(slug, find, &mut Vec::new(), &mut HashSet::new(), &mut order)?;
        let top = order.last().context("empty stack")?;
        let mut stack = Stack {
            slug: slug.into(),
            title: top.title.clone(),
            layers: order.iter().map(|l| l.slug.clone()).collect(),
            languages: Vec::new(),
            // Only the layer itself says where it applies.
            detect: top.detect.clone(),
            exclude: top.exclude.clone(),
            classes: BTreeMap::new(),
            names: BTreeMap::new(),
            patterns: Vec::new(),
            analysis: Map::new(),
        };
        let mut patterns: Vec<Rule> = Vec::new();
        for layer in &order {
            if !layer.languages.is_empty() {
                stack.languages.clone_from(&layer.languages);
            }
            for (id, class) in &layer.classes {
                match class {
                    Some(class) => stack.classes.insert(id.clone(), class.clone()),
                    None => stack.classes.remove(id),
                };
            }
            for key in &layer.drop_calls {
                stack.names.remove(key);
                patterns.retain(|r| r.call.key() != key);
            }
            // A layer's entries for a name replace the parents' entries for it.
            // Two entries in one layer (`yaml.load`, `pickle.load`) both stay.
            for call in &layer.calls {
                stack.names.remove(call.key());
                patterns.retain(|r| r.layer == layer.slug || r.call.key() != call.key());
            }
            for call in &layer.calls {
                let rule = Rule {
                    call: call.clone(),
                    layer: layer.slug.clone(),
                };
                match &call.name {
                    Some(name) => stack.names.entry(name.clone()).or_default().push(rule),
                    None => patterns.push(rule),
                }
            }
            merge(&mut stack.analysis, &layer.analysis);
        }
        for rule in stack.names.values().flatten().chain(&patterns) {
            ensure!(
                stack.classes.contains_key(&rule.call.class),
                "call {:?} from layer {:?} has no class {:?}",
                rule.call.key(),
                rule.layer,
                rule.call.class
            );
        }
        for rule in patterns {
            let source = rule.call.pattern.clone().unwrap_or_default();
            stack.patterns.push((Pattern::new(&source)?, rule));
        }
        Ok(stack)
    }

    pub fn covers(&self, language: &str) -> bool {
        self.languages.iter().any(|l| l == language)
    }

    /// Does a rule match this callee? `line` is the source line of the call;
    /// without it, rules that look at the text before the name do not match.
    pub fn call(&self, language: &str, callee: &str, line: Option<&str>) -> Option<Hit<'_>> {
        let fits = |rule: &&Rule| {
            let c = &rule.call;
            (c.languages.is_empty() || c.languages.iter().any(|l| l == language))
                && (c.qualifier.is_empty() && !c.bare
                    || line.is_some_and(|line| before_matches(line, callee, c)))
        };
        let by_name = self
            .names
            .get(callee)
            .and_then(|rules| rules.iter().find(fits));
        let rule = by_name.or_else(|| {
            let mut all = self.patterns.iter();
            all.find(|(p, r)| p.is_match(callee) && fits(&r))
                .map(|(_, r)| r)
        })?;
        let class = self.classes.get(&rule.call.class)?;
        Some(Hit {
            class: &rule.call.class,
            label: &class.label,
            why: rule.call.why.as_deref().unwrap_or(&class.why),
            safer: rule.call.safe_alternative.as_deref(),
            layer: &rule.layer,
        })
    }

    /// Do the rules for this callee look at the text before it?
    pub fn needs_line(&self, callee: &str) -> bool {
        self.names.get(callee).is_some_and(|all| {
            all.iter()
                .any(|r| r.call.bare || !r.call.qualifier.is_empty())
        })
    }

    /// The rule behind a call the C analysis reported.
    pub fn rule(&self, callee: &str) -> Option<&Rule> {
        let by_name = self.names.get(callee).and_then(|r| r.first());
        by_name.or_else(|| {
            let mut all = self.patterns.iter();
            all.find(|(p, _)| p.is_match(callee)).map(|(_, r)| r)
        })
    }

    /// The rules in the shape the structural C analysis reads.
    pub fn c_rules(&self) -> Value {
        let entry = |rule: &Rule| {
            let mut m = rule.call.extra.clone();
            if let Some(name) = &rule.call.name {
                m.insert("name".into(), json!(name));
            }
            if let Some(pattern) = &rule.call.pattern {
                m.insert("pattern".into(), json!(pattern));
            }
            m.insert("sink_class".into(), json!(rule.call.class));
            let why = rule.call.why.as_ref().or_else(|| {
                // The analysis has no default for a pattern's reason.
                let class = self.classes.get(&rule.call.class)?;
                rule.call.pattern.as_ref().map(|_| &class.why)
            });
            if let Some(why) = why {
                m.insert("why".into(), json!(why));
            }
            if let Some(safe) = &rule.call.safe_alternative {
                m.insert("safe_alternative".into(), json!(safe));
            }
            Value::Object(m)
        };
        // The C analysis sees bare names, so a rule that needs more is left out.
        let plain = |r: &&Rule| r.call.qualifier.is_empty() && !r.call.bare;
        let mut out = self.analysis.clone();
        out.insert(
            "sink_classes".into(),
            self.classes
                .iter()
                .map(|(id, c)| (id.clone(), json!({"cwe": c.cwe, "why": c.why})))
                .collect::<Map<_, _>>()
                .into(),
        );
        out.insert(
            "functions".into(),
            self.names
                .values()
                .filter_map(|r| r.iter().find(plain))
                .map(entry)
                .collect(),
        );
        out.insert(
            "function_patterns".into(),
            self.patterns.iter().map(|(_, r)| entry(r)).collect(),
        );
        Value::Object(out)
    }
}

/// Every label on the way to this one: `a.b.c` gives `a`, `a.b`, `a.b.c`.
pub fn with_ancestors(label: &str) -> impl Iterator<Item = &str> {
    label
        .match_indices('.')
        .map(|(i, _)| &label[..i])
        .chain(std::iter::once(label))
}

fn visit(
    slug: &str,
    find: &dyn Fn(&str) -> Option<Layer>,
    path: &mut Vec<String>,
    done: &mut HashSet<String>,
    order: &mut Vec<Layer>,
) -> Result<()> {
    if done.contains(slug) {
        return Ok(());
    }
    ensure!(
        !path.iter().any(|s| s == slug),
        "layers extend each other: {} > {slug}",
        path.join(" > ")
    );
    ensure!(path.len() < 16, "more than 16 layers deep");
    let layer = find(slug).with_context(|| match path.last() {
        Some(child) => format!("layer {child:?} extends {slug:?}, which is missing"),
        None => format!("no layer {slug:?}"),
    })?;
    layer.check().with_context(|| format!("layer {slug:?}"))?;
    path.push(slug.into());
    for parent in &layer.extends {
        visit(parent, find, path, done, order)?;
    }
    path.pop();
    done.insert(slug.into());
    order.push(layer);
    Ok(())
}

fn merge(into: &mut Map<String, Value>, from: &Map<String, Value>) {
    for (key, value) in from {
        match (into.get_mut(key), value) {
            (Some(Value::Object(old)), Value::Object(new)) => merge(old, new),
            (_, Value::Null) => {
                into.remove(key);
            }
            _ => {
                into.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Is `callee` called on this line with what the rule wants before it?
fn before_matches(line: &str, callee: &str, call: &Call) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    line.match_indices(callee).any(|(at, _)| {
        let after = &line[at + callee.len()..];
        if after.starts_with(word) || line[..at].ends_with(word) {
            return false;
        }
        let head = line[..at].trim_end();
        let owner = ["?.", "::", "->", "."]
            .iter()
            .find_map(|sep| head.strip_suffix(sep));
        match owner {
            None => call.bare,
            Some(owner) => {
                let owner = owner.trim_end();
                call.qualifier.iter().any(|q| {
                    owner
                        .strip_suffix(q.as_str())
                        .is_some_and(|rest| !q.starts_with(word) || !rest.ends_with(word))
                })
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(v: Value) -> Layer {
        let mut v = v;
        v["format"] = json!(LAYER_FORMAT);
        v["title"] = v["slug"].clone();
        Layer::parse(v.to_string().as_bytes()).unwrap()
    }

    fn stack(slug: &str, layers: &[Layer]) -> Result<Stack> {
        Stack::resolve(slug, &|s| layers.iter().find(|l| l.slug == s).cloned())
    }

    fn family() -> Vec<Layer> {
        vec![
            layer(json!({"slug": "c", "languages": ["c"],
                "classes": {"copy": {"label": "memory.copy", "why": "base", "cwe": ["CWE-787"]}},
                "calls": [{"name": "memcpy", "class": "copy"}, {"name": "bcopy", "class": "copy"}],
                "analysis": {"engine": {"a": 1, "b": {"x": 1}}}})),
            layer(json!({"slug": "kernel", "extends": ["c"],
                "classes": {"user": {"label": "memory.copy.from-user", "why": "user"}},
                "calls": [{"name": "copyin", "class": "user"},
                          {"name": "memcpy", "class": "copy", "why": "kernel"},
                          {"pattern": "^get_user", "class": "user"}],
                "drop_calls": ["bcopy"],
                "analysis": {"engine": {"b": {"y": 2}}}})),
        ]
    }

    #[test]
    fn a_child_adds_replaces_and_removes() {
        let s = stack("kernel", &family()).unwrap();
        assert_eq!(s.layers, ["c", "kernel"]);
        assert_eq!(s.languages, ["c"], "inherited");
        assert_eq!(s.call("c", "bcopy", None), None);
        let hit = s.call("c", "memcpy", None).unwrap();
        assert_eq!((hit.why, hit.layer), ("kernel", "kernel"));
        assert_eq!(
            s.call("c", "get_user_8", None).unwrap().label,
            "memory.copy.from-user"
        );
        assert_eq!(s.analysis["engine"], json!({"a": 1, "b": {"x": 1, "y": 2}}));
    }

    #[test]
    fn broken_stacks_are_errors() {
        let a = layer(json!({"slug": "a", "extends": ["b"]}));
        let b = layer(json!({"slug": "b", "extends": ["a"]}));
        let cycle = stack("a", &[a.clone(), b]).unwrap_err().to_string();
        assert!(cycle.contains("extend each other"), "{cycle}");
        assert!(stack("a", &[a])
            .unwrap_err()
            .to_string()
            .contains("missing"));
        let no_class = layer(json!({"slug": "x", "calls": [{"name": "f", "class": "gone"}]}));
        assert!(stack("x", &[no_class]).is_err());
        for bad in [
            json!({"format": LAYER_FORMAT, "slug": "x", "title": "x", "surprise": 1}),
            json!({"format": LAYER_FORMAT, "slug": "../x", "title": "x"}),
            json!({"format": LAYER_FORMAT, "slug": "x", "title": "x",
                   "classes": {"a": {"label": "made.up", "why": ""}}}),
            json!({"format": LAYER_FORMAT, "slug": "x", "title": "x",
                   "calls": [{"name": "f", "class": "a", "len_argg": 1}]}),
        ] {
            assert!(Layer::parse(bad.to_string().as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_text_before_a_call_decides_ambiguous_names() {
        let s = stack(
            "py",
            &[layer(json!({"slug": "py", "languages": ["python"],
                "classes": {"cmd": {"label": "injection.command", "why": ""},
                            "code": {"label": "injection.code", "why": ""},
                            "load": {"label": "deserialization.unsafe", "why": ""}},
                "calls": [{"name": "run", "qualifier": ["subprocess"], "class": "cmd"},
                          {"name": "eval", "bare": true, "class": "code"},
                          {"name": "exec", "qualifier": ["getRuntime()"], "class": "cmd"},
                          {"name": "load", "qualifier": ["yaml"], "class": "load"}]}))],
        )
        .unwrap();
        let hit = |callee: &str, line: &str| s.call("python", callee, Some(line)).is_some();
        assert!(hit("run", "    x = subprocess.run(cmd, shell=True)"));
        assert!(!hit("run", "app.run()"));
        assert!(!hit("run", "mysubprocess.run(cmd)"));
        assert!(hit("eval", "return eval(text)"));
        assert!(!hit("eval", "model.eval()"));
        assert!(!hit("eval", "evaluate(x)"));
        assert!(hit("exec", "Runtime.getRuntime().exec(cmd);"));
        assert!(hit("load", "yaml . load(f)"));
        assert_eq!(s.call("python", "run", None), None, "no text, no claim");
    }

    #[test]
    fn labels_carry_their_ancestors() {
        let all: Vec<_> = with_ancestors("memory.copy.from-user").collect();
        assert_eq!(all, ["memory", "memory.copy", "memory.copy.from-user"]);
    }
}
