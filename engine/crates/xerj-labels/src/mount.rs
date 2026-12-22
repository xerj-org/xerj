//! Which pack labels which file.

use std::collections::HashSet;
use std::sync::Arc;

use crate::layer::Stack;

/// A pack applied to one folder.
#[derive(Debug, Clone)]
pub struct Mount {
    /// The product's top folder, relative to the indexed root. Empty: the root.
    pub base: String,
    /// The folder the pack covers, relative to the indexed root.
    pub root: String,
    pub stack: Arc<Stack>,
}

#[derive(Debug, Default)]
pub struct Mounts(Vec<Mount>);

impl Mounts {
    /// Apply each stack where its marker files are; one without markers covers
    /// the whole tree. A stack named by the user (`forced`) that finds no
    /// marker also covers the whole tree: someone may index only `sys/kern`.
    pub fn place(stacks: &[(Arc<Stack>, bool)], files: &[String]) -> Mounts {
        let known: HashSet<&str> = files.iter().map(String::as_str).collect();
        let mut mounts: Vec<Mount> = Vec::new();
        for (stack, forced) in stacks {
            let mut found: Vec<(String, String)> = Vec::new();
            for detect in &stack.detect {
                let marker = &detect.all[0];
                for file in files {
                    let Some(base) = file.strip_suffix(marker.as_str()) else {
                        continue;
                    };
                    if !(base.is_empty() || base.ends_with('/')) {
                        continue;
                    }
                    let all = &detect.all[1..];
                    if all
                        .iter()
                        .all(|m| known.contains(format!("{base}{m}").as_str()))
                    {
                        let base = base.trim_end_matches('/').to_string();
                        let root = join(&base, &detect.root);
                        found.push((base, root));
                    }
                }
            }
            if found.is_empty() && (stack.detect.is_empty() || *forced) {
                found.push((String::new(), String::new()));
            }
            mounts.extend(found.into_iter().map(|(base, root)| Mount {
                base,
                root,
                stack: Arc::clone(stack),
            }));
        }
        // Deepest folder first, then the pack with more layers. The slug makes
        // the order of equal packs independent of how they were given.
        mounts.sort_by(|a, b| {
            (b.root.len(), b.stack.layers.len())
                .cmp(&(a.root.len(), a.stack.layers.len()))
                .then_with(|| (&a.stack.slug, &a.root).cmp(&(&b.stack.slug, &b.root)))
        });
        mounts.dedup_by(|a, b| a.root == b.root && a.stack.slug == b.stack.slug);
        Mounts(mounts)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Mount> {
        self.0.iter()
    }

    /// The pack for a file, or `None` when nothing covers its language.
    pub fn of(&self, file: &str, language: &str) -> Option<&Mount> {
        self.0
            .iter()
            .find(|m| m.stack.covers(language) && within(file, &m.root) && !m.excludes(file))
    }
}

impl Mount {
    fn excludes(&self, file: &str) -> bool {
        self.stack
            .exclude
            .iter()
            .any(|folder| within(file, &join(&self.base, folder)))
    }
}

fn join(base: &str, below: &str) -> String {
    let below = below.trim_matches('/');
    match (base.is_empty(), below.is_empty()) {
        (true, _) => below.to_string(),
        (_, true) => base.to_string(),
        _ => format!("{base}/{below}"),
    }
}

fn within(file: &str, folder: &str) -> bool {
    folder.is_empty()
        || file
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layer::{Layer, LAYER_FORMAT};
    use serde_json::{json, Value};

    fn stacks(all: &[Value]) -> Vec<Arc<Stack>> {
        let layers: Vec<Layer> = all
            .iter()
            .map(|v| {
                let mut v = v.clone();
                v["format"] = json!(LAYER_FORMAT);
                v["title"] = v["slug"].clone();
                Layer::parse(v.to_string().as_bytes()).unwrap()
            })
            .collect();
        layers
            .iter()
            .map(|l| {
                let find = |s: &str| layers.iter().find(|l| l.slug == s).cloned();
                Arc::new(Stack::resolve(&l.slug, &find).unwrap())
            })
            .collect()
    }

    #[test]
    fn nested_products_each_label_their_own_folder() {
        let all = stacks(&[
            json!({"slug": "c", "languages": ["c"]}),
            json!({"slug": "python", "languages": ["python"]}),
            json!({"slug": "bsd", "extends": ["c"], "exclude": ["sys/contrib/tool"],
                   "detect": [{"all": ["sys/kern/exec.c", "sys/sys/param.h"], "root": "sys"}]}),
            json!({"slug": "ssl", "extends": ["c"],
                   "detect": [{"all": ["ssl/ssl_lib.c"]}]}),
        ]);
        let all: Vec<_> = all.into_iter().map(|s| (s, false)).collect();
        let files: Vec<String> = [
            "src/sys/kern/exec.c",
            "src/sys/sys/param.h",
            "src/sys/contrib/tool/main.c",
            "src/sys/crypto/openssl/ssl/ssl_lib.c",
            "src/sys/tools/gen.py",
            "src/bin/ls.c",
            "src/myssl/ssl_lib.c",
        ]
        .map(String::from)
        .to_vec();
        let mounts = Mounts::place(&all, &files);
        let pack = |f: &str, l: &str| mounts.of(f, l).map(|m| m.stack.slug.clone());
        assert_eq!(pack(&files[0], "c").unwrap(), "bsd");
        assert_eq!(pack(&files[2], "c").unwrap(), "c", "excluded folder");
        assert_eq!(pack(&files[3], "c").unwrap(), "ssl", "deepest wins");
        assert_eq!(pack(&files[4], "python").unwrap(), "python");
        assert_eq!(pack(&files[5], "c").unwrap(), "c", "outside the product");
        assert_eq!(
            pack(&files[6], "c").unwrap(),
            "c",
            "markers match whole names"
        );
        assert_eq!(pack(&files[0], "go"), None);
    }

    #[test]
    fn a_named_pack_covers_a_partial_tree() {
        let all = stacks(&[json!({"slug": "bsd", "languages": ["c"],
                   "detect": [{"all": ["sys/kern/exec.c"], "root": "sys"}]})]);
        let files = vec!["kern/exec.c".to_string()];
        let auto = Mounts::place(&[(all[0].clone(), false)], &files);
        assert!(auto.of(&files[0], "c").is_none());
        let named = Mounts::place(&[(all[0].clone(), true)], &files);
        assert!(named.of(&files[0], "c").is_some());
    }
}
