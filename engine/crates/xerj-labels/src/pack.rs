//! The file a pack is distributed as: its whole stack of layers plus what past
//! bugs looked like, as zstd-compressed JSON.

use std::io::Read;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::layer::{valid_slug, Layer, Stack, LAYER_FORMAT};

/// Compressed and unpacked size limits. A pack is a download from outside.
pub const MAX_FILE: u64 = 64 << 20;
const MAX_JSON: u64 = 512 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pack {
    pub format: String,
    pub slug: String,
    pub version: String,
    /// Every layer of the stack, parents first.
    pub layers: Vec<Layer>,
    /// Functions changed by security fixes, before and after.
    #[serde(default)]
    pub bugs: Vec<Value>,
    #[serde(default)]
    pub advisories: Vec<Value>,
    /// Where the content came from: repositories, commits, licences.
    #[serde(default)]
    pub provenance: Map<String, Value>,
}

impl Pack {
    pub fn decode(bytes: &[u8]) -> Result<Pack> {
        let mut json = Vec::new();
        zstd::Decoder::new(bytes)?
            .take(MAX_JSON + 1)
            .read_to_end(&mut json)
            .context("not a label pack file")?;
        ensure!(json.len() as u64 <= MAX_JSON, "the label pack is too large");
        let pack: Pack = serde_json::from_slice(&json).context("not a label pack file")?;
        ensure!(
            pack.format == LAYER_FORMAT,
            "format is {:?}, this build reads {LAYER_FORMAT:?}",
            pack.format
        );
        ensure!(valid_slug(&pack.slug), "the slug is not a plain name");
        pack.stack()?;
        Ok(pack)
    }

    /// The same content always gives the same bytes.
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.stack()?;
        Ok(zstd::encode_all(&*serde_json::to_vec(self)?, 19)?)
    }

    /// Resolved from the pack's own layers, so a pack means the same in every
    /// version of XERJ.
    pub fn stack(&self) -> Result<Stack> {
        Stack::resolve(&self.slug, &|slug| {
            self.layers.iter().find(|l| l.slug == slug).cloned()
        })
        .with_context(|| format!("label pack {:?}", self.slug))
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pack_survives_the_round_trip_and_carries_its_parents() {
        let layers = ["c", "c-kernel", "freebsd-kernel"]
            .map(|s| crate::builtin::layer(s).unwrap())
            .to_vec();
        let mut pack = Pack {
            format: LAYER_FORMAT.into(),
            slug: "freebsd-kernel".into(),
            version: "1".into(),
            layers,
            bugs: vec![],
            advisories: vec![],
            provenance: Map::new(),
        };
        let bytes = pack.encode().unwrap();
        assert_eq!(bytes, pack.encode().unwrap());
        let back = Pack::decode(&bytes).unwrap();
        assert_eq!(
            back.stack().unwrap().c_rules(),
            crate::builtin::stack("freebsd-kernel").unwrap().c_rules()
        );
        pack.layers.remove(0);
        assert!(pack.encode().is_err(), "a parent is missing");
        assert!(Pack::decode(b"junk").is_err());
        assert!(Pack::decode(&bytes[..bytes.len() / 2]).is_err());
    }
}
