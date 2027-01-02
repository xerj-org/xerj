//! The packs this build may download, pinned by hash. A pack that changed on
//! the server after this build was made is refused, so no other signature is
//! needed.

use std::sync::OnceLock;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub slug: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
}

pub fn entries() -> &'static [Entry] {
    static ALL: OnceLock<Vec<Entry>> = OnceLock::new();
    ALL.get_or_init(|| {
        serde_json::from_str(include_str!("../packs/registry.json"))
            .expect("packs/registry.json is valid (unit-tested)")
    })
}

pub fn entry(slug: &str) -> Option<&'static Entry> {
    entries().iter().find(|e| e.slug == slug)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_is_pinned_and_has_a_layer_to_be_detected_by() {
        for e in entries() {
            assert!(crate::builtin::layer(&e.slug).is_some(), "{}", e.slug);
            assert!(e.sha256.len() == 64 && e.url.starts_with("https://"));
            assert!(e.bytes > 0 && e.bytes <= crate::pack::MAX_FILE);
        }
    }
}
