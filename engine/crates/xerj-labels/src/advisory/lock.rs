//! The lock file: which advisories exist, the hash of every input, and the commits that fixed each one.
//!
//! Resolving a fix takes network access and judgement calls; the lock records the answer once, so that every later
//! build reads the same inputs and gives the same records.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::ser::PrettyFormatter;

use super::freebsd::{id_key, IdKey};
use super::pytext::re;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lock {
    pub version: u32,
    #[serde(with = "chronological")]
    pub advisories: BTreeMap<IdKey, LockEntry>,
}

/// How the fix was found; see `resolve`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockEntry {
    pub url: String,
    pub sha256: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<LockCommit>,
    /// File versions a published patch applies to, when no commit holds the fix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base: Vec<LockBase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<LockPatch>,
    /// The patch is printed in the advisory itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inline: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub note: Vec<String>,
    /// `path:function` of every kernel function the fix changes.
    #[serde(default)]
    pub functions: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockCommit {
    pub hash: String,
    /// Only these files of the commit belong to this advisory; absent when all do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// Set when this commit was found another way than the entry's `method`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

impl LockCommit {
    pub(super) fn covers(&self, path: &str) -> bool {
        self.paths
            .as_ref()
            .is_none_or(|p| p.iter().any(|x| x == path))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockBase {
    pub path: String,
    pub commit: String,
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockPatch {
    pub url: String,
    pub sha256: String,
}

impl Default for Lock {
    fn default() -> Self {
        Lock {
            version: 1,
            advisories: BTreeMap::new(),
        }
    }
}

impl Lock {
    pub fn parse(text: &str) -> Result<Lock> {
        let lock: Lock = serde_json::from_str(text).context("advisory lock file")?;
        // Hashes reach the git command line.
        for (key, entry) in &lock.advisories {
            let hashes = entry
                .commits
                .iter()
                .map(|c| &c.hash)
                .chain(entry.base.iter().map(|b| &b.commit));
            for hash in hashes {
                ensure!(
                    re!("^[0-9a-f]{40}$").is_match(hash),
                    "{}: {hash:?} is not a commit hash",
                    key.id
                );
            }
        }
        Ok(lock)
    }

    /// The lock in `path`, or an empty one when there is no such file.
    pub fn load(path: &Path) -> Result<Lock> {
        match std::fs::read_to_string(path) {
            Ok(text) => Lock::parse(&text).with_context(|| path.display().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Lock::default()),
            Err(e) => Err(e).with_context(|| path.display().to_string()),
        }
    }

    pub fn get(&self, id: &str) -> Option<&LockEntry> {
        self.advisories.get(&id_key(id)?)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.advisories.keys().map(|k| k.id.as_str())
    }

    /// The file's text: one-space indent, one value per line, so that a change gives a readable diff.
    pub fn to_text(&self) -> String {
        let mut out = Vec::new();
        let mut ser =
            serde_json::Serializer::with_formatter(&mut out, PrettyFormatter::with_indent(b" "));
        self.serialize(&mut ser)
            .expect("a lock has only string keys");
        out.push(b'\n');
        String::from_utf8(out).expect("JSON is UTF-8")
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        super::write_atomic(path, self.to_text().as_bytes())
    }
}

/// Entries are kept in the order the advisories were published, not in the order of their names.
mod chronological {
    use super::*;
    use serde::de::Error;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<IdKey, LockEntry>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_map(map.iter().map(|(k, v)| (&k.id, v)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<IdKey, LockEntry>, D::Error> {
        BTreeMap::<String, LockEntry>::deserialize(d)?
            .into_iter()
            .map(|(id, entry)| match id_key(&id) {
                Some(key) => Ok((key, entry)),
                None => Err(D::Error::custom(format!("{id:?} is not an advisory id"))),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = r#"{
 "version": 1,
 "advisories": {
  "SA-96:01.a": {
   "url": "u",
   "sha256": "0",
   "method": "patch",
   "inline": true,
   "functions": []
  },
  "SA-00:02.b": {
   "url": "u",
   "sha256": "0",
   "method": "git",
   "branch": "stable/4",
   "commits": [
    {
     "hash": "7c60d0c16fe3847b1439874b056bbd53132354c7",
     "paths": [
      "sys/é.c"
     ]
    }
   ],
   "functions": []
  }
 }
}
"#;

    #[test]
    fn round_trip_is_exact() {
        let lock = Lock::parse(TEXT).unwrap();
        assert_eq!(lock.ids().collect::<Vec<_>>(), ["SA-96:01.a", "SA-00:02.b"]);
        assert_eq!(lock.to_text(), TEXT);
    }

    #[test]
    fn bad_ids_and_hashes_are_refused() {
        assert!(Lock::parse(&TEXT.replace("SA-00:02.b", "../x")).is_err());
        assert!(Lock::parse(&TEXT.replace("SA-00:02.b", "SA-00:02./../x")).is_err());
        assert!(Lock::parse(&TEXT.replace("7c60d0", "--all=")).is_err());
    }
}
