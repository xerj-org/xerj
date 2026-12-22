//! The layers that ship in the binary. They need no download.

use anyhow::Result;

use crate::layer::{Layer, Stack};

macro_rules! layers {
    ($($slug:literal),* $(,)?) => {
        const FILES: &[(&str, &str)] =
            &[$(($slug, include_str!(concat!("../packs/", $slug, ".json")))),*];
    };
}

layers!(
    "c",
    "c-kernel",
    "cpp",
    "csharp",
    "django",
    "freebsd-kernel",
    "go",
    "java",
    "javascript",
    "linux-kernel",
    "node",
    "openssl",
    "php",
    "python",
    "ruby",
    "rust",
);

pub fn slugs() -> impl Iterator<Item = &'static str> {
    FILES.iter().map(|(slug, _)| *slug)
}

pub fn layer(slug: &str) -> Option<Layer> {
    let (_, json) = FILES.iter().find(|(s, _)| *s == slug)?;
    // Unit tests parse every file, so this cannot fail in a released binary.
    Layer::parse(json.as_bytes()).ok()
}

pub fn stack(slug: &str) -> Result<Stack> {
    Stack::resolve(slug, &layer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn every_layer_resolves_and_uses_the_shared_vocabulary() {
        let known: BTreeMap<String, String> =
            serde_json::from_str(include_str!("../packs/labels.json")).unwrap();
        for (slug, json) in FILES {
            let parsed = Layer::parse(json.as_bytes()).unwrap_or_else(|e| panic!("{slug}: {e:#}"));
            assert_eq!(parsed.slug, *slug);
            let stack = stack(slug).unwrap_or_else(|e| panic!("{slug}: {e:#}"));
            assert!(!stack.languages.is_empty(), "{slug} labels no language");
            for class in stack.classes.values() {
                assert!(known.contains_key(&class.label), "{slug}: {}", class.label);
            }
        }
    }

    /// Splitting the FreeBSD rules into layers must not have changed them.
    #[test]
    fn known_calls_keep_their_meaning_in_every_layer() {
        let hit = |pack: &str, lang: &str, callee: &str, line: &str| {
            let s = stack(pack).unwrap();
            let label = s
                .call(lang, callee, Some(line))
                .map(|h| h.label.to_string());
            label
        };
        for (pack, lang, callee, line, root) in [
            ("c", "c", "strcpy", "strcpy(a, b);", "memory"),
            (
                "freebsd-kernel",
                "c",
                "copyin",
                "error = copyin(u, k, n);",
                "memory",
            ),
            (
                "linux-kernel",
                "c",
                "copy_from_user",
                "copy_from_user(k, u, n)",
                "memory",
            ),
            (
                "python",
                "python",
                "run",
                "subprocess.run(c, shell=True)",
                "injection",
            ),
            (
                "node",
                "typescript",
                "exec",
                "child_process.exec(c)",
                "injection",
            ),
        ] {
            let label = hit(pack, lang, callee, line);
            assert!(
                label.as_deref().is_some_and(|l| l.starts_with(root)),
                "{pack} {callee}: {label:?}"
            );
        }
        assert_eq!(
            hit("node", "typescript", "exec", "pattern.exec(text)"),
            None
        );
        assert_eq!(hit("python", "python", "eval", "model.eval()"), None);
    }
}
