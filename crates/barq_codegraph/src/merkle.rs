use crate::error::CodeGraphError;
use crate::parser::SupportedLanguage;
use hex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use walkdir::{DirEntry, WalkDir};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MerkleSnapshot {
    pub files: BTreeMap<String, String>,
    pub root_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MerkleDiff {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub root_hash: String,
}

impl MerkleDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }
}

pub fn scan_workspace_merkle(root: &Path) -> Result<MerkleSnapshot, CodeGraphError> {
    let mut files = BTreeMap::new();
    let walker = WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| !should_skip_entry(entry));

    for entry_result in walker {
        let entry = entry_result.map_err(|err| {
            CodeGraphError::Io(std::io::Error::other(format!("walkdir error: {err}")))
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if SupportedLanguage::from_path(path).is_none() {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = fs::read(path)?;
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        files.insert(relative, hex::encode(hasher.finalize()));
    }

    let mut root_hasher = Sha256::new();
    for (relative_path, digest) in &files {
        root_hasher.update(relative_path.as_bytes());
        root_hasher.update(b":");
        root_hasher.update(digest.as_bytes());
        root_hasher.update(b"\n");
    }

    Ok(MerkleSnapshot {
        files,
        root_hash: hex::encode(root_hasher.finalize()),
    })
}

pub fn diff_merkle(previous: &BTreeMap<String, String>, current: &MerkleSnapshot) -> MerkleDiff {
    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut deleted = Vec::new();

    for (path, current_hash) in &current.files {
        match previous.get(path) {
            None => added.push(path.clone()),
            Some(previous_hash) if previous_hash != current_hash => modified.push(path.clone()),
            Some(_) => {}
        }
    }
    for path in previous.keys() {
        if !current.files.contains_key(path) {
            deleted.push(path.clone());
        }
    }

    MerkleDiff {
        added,
        modified,
        deleted,
        root_hash: current.root_hash.clone(),
    }
}

fn should_skip_entry(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    matches!(
        name.as_ref(),
        ".git" | ".barq" | "target" | "node_modules" | ".hikmah" | ".forge"
    )
}
