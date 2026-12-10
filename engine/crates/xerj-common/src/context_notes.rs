//! User-written context data; matching never reads the local filesystem.
//! Approach reference: MIT tobi/qmd@335195b753096a232a6a0171ec9c1e11f0d51719,
//! src/collections.ts:1104-1138. This matcher independently enforces components.
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_NOTE_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    Prefix,
    Folder,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextNote {
    pub scope_kind: ScopeKind,
    pub prefix: String,
    pub rel_path: String,
    pub root: Option<String>,
    pub text: String,
}

impl ContextNote {
    pub fn new(
        kind: ScopeKind,
        prefix: &str,
        path: &str,
        root: Option<&str>,
        text: &str,
    ) -> Result<Self, String> {
        validate_prefix(prefix)?;
        let rel_path = normalize_rel_path(path)?;
        match kind {
            ScopeKind::Prefix if !rel_path.is_empty() || root.is_some() => {
                return Err("a prefix context has no folder path or root".into());
            }
            ScopeKind::Folder
                if root.is_none_or(|r| r.is_empty() || r.chars().any(char::is_control)) =>
            {
                return Err("a folder context requires an unambiguous run root".into());
            }
            _ => {}
        }
        Ok(Self {
            scope_kind: kind,
            prefix: prefix.into(),
            rel_path,
            root: root.map(str::to_owned),
            text: validate_text(text)?,
        })
    }

    /// Root ownership is checked by the persistence layer before replacement.
    /// Length framing keeps the caller-selected tuple unambiguous.
    pub fn id(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(match self.scope_kind {
            ScopeKind::Prefix => b"prefix".as_slice(),
            ScopeKind::Folder => b"folder".as_slice(),
        });
        for part in [&self.prefix, &self.rel_path] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }

    pub fn validate(&self) -> Result<(), String> {
        let normalized = Self::new(
            self.scope_kind,
            &self.prefix,
            &self.rel_path,
            self.root.as_deref(),
            &self.text,
        )?;
        if normalized != *self {
            return Err("stored context note is not normalized".into());
        }
        Ok(())
    }
}

pub fn validate_text(text: &str) -> Result<String, String> {
    if text.len() > MAX_NOTE_BYTES {
        return Err(format!("context note exceeds {MAX_NOTE_BYTES} UTF-8 bytes"));
    }
    let text = text.replace("\r\n", "\n");
    if text.trim().is_empty() {
        return Err("context note must not be empty or whitespace".into());
    }
    if text.chars().any(|c| c.is_control() && c != '\n') {
        return Err("context note contains a control character (only LF is allowed)".into());
    }
    Ok(text)
}

fn validate_prefix(prefix: &str) -> Result<(), String> {
    if !prefix.starts_with(|c: char| c.is_ascii_lowercase())
        || !prefix
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err("context prefix must be a normalized, single index prefix".into());
    }
    Ok(())
}

/// These are index-relative `/` components, not host OS paths. A backslash
/// remains a filename character, as it does in autoindex's Unix `ax_path`.
pub fn normalize_rel_path(path: &str) -> Result<String, String> {
    if path.chars().any(char::is_control) {
        return Err("context path contains a control character".into());
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            ".." => return Err("context path must not contain '..' components".into()),
            "" | "." => {}
            _ => parts.push(part),
        }
    }
    Ok(parts.join("/"))
}

pub fn path_is_under(path: &str, ancestor: &str) -> bool {
    ancestor.is_empty()
        || path == ancestor
        || path
            .strip_prefix(ancestor)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

/// A folder wins over the prefix default, then its deepest ancestor wins.
/// Equal-best notes or multiple candidate roots without a selected root are
/// errors rather than iteration-order-dependent answers.
pub fn nearest_context<'a>(
    notes: &'a [ContextNote],
    prefix: &str,
    root: Option<&str>,
    path: &str,
) -> Result<Option<&'a ContextNote>, String> {
    validate_prefix(prefix)?;
    let path = normalize_rel_path(path)?;
    let mut roots = BTreeSet::new();
    let mut best: Option<(&ContextNote, (bool, usize))> = None;
    let mut ambiguous = false;
    for note in notes.iter().filter(|n| n.prefix == prefix) {
        note.validate()?;
        let folder = note.scope_kind == ScopeKind::Folder;
        if folder {
            if root.is_some_and(|r| note.root.as_deref() != Some(r))
                || !path_is_under(&path, &note.rel_path)
            {
                continue;
            }
            roots.insert(note.root.as_deref());
            if root.is_none() && roots.len() > 1 {
                return Err("ambiguous context roots; select the indexed run root".into());
            }
        }
        let priority = (
            folder,
            note.rel_path.split('/').filter(|p| !p.is_empty()).count(),
        );
        match best {
            Some((_, old)) if old == priority => {
                ambiguous = true;
            }
            Some((_, old)) if old > priority => {}
            _ => {
                best = Some((note, priority));
                ambiguous = false;
            }
        }
    }
    if ambiguous {
        return Err("ambiguous context notes at the same scope and depth".into());
    }
    Ok(best.map(|(note, _)| note))
}

/// User-facing retrieval scope; the companion is never a data source.
pub fn index_selector_matches(pattern: &str, name: &str) -> bool {
    let name = name.as_bytes();
    let mut row = vec![false; name.len() + 1];
    row[0] = true;
    for token in pattern.bytes() {
        let mut next = vec![false; name.len() + 1];
        if token == b'*' {
            next[0] = row[0];
        }
        for i in 1..=name.len() {
            next[i] = if token == b'*' {
                row[i] || next[i - 1]
            } else {
                row[i - 1] && (token == b'?' || token == name[i - 1])
            };
        }
        row = next;
    }
    row[name.len()]
}

pub fn search_scope(scope: &str) -> String {
    if scope.split(',').any(|part| {
        !part.starts_with('-')
            && (part == "_all" || index_selector_matches(part, crate::AUTOINDEX_CONTEXT_INDEX))
    }) && !scope
        .split(',')
        .any(|part| part == format!("-{}", crate::AUTOINDEX_CONTEXT_INDEX))
    {
        format!("{scope},-{}", crate::AUTOINDEX_CONTEXT_INDEX)
    } else {
        scope.to_owned()
    }
}

pub fn hit_context(hit: &serde_json::Value) -> Option<ContextNote> {
    let note: ContextNote = serde_json::from_value(hit.get("context")?.clone()).ok()?;
    note.validate().ok()?;
    Some(note)
}
