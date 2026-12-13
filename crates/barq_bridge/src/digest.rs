use crate::error::BridgeError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpToolDescriptor {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_schema", rename = "inputSchema")]
    pub input_schema: serde_json::Value,
}

fn default_schema() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

/// Recursively sort JSON object keys so digests remain deterministic even when `preserve_order` is enabled.
pub fn canonicalize_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut sorted_keys: Vec<&String> = map.keys().collect();
            sorted_keys.sort();
            let mut canonical_map = serde_json::Map::new();
            for key in sorted_keys {
                if let Some(entry_value) = map.get(key) {
                    canonical_map.insert(key.clone(), canonicalize_json(entry_value));
                }
            }
            serde_json::Value::Object(canonical_map)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize_json).collect())
        }
        other => other.clone(),
    }
}

pub fn compute_tools_digest(tools: &[McpToolDescriptor]) -> Result<String, BridgeError> {
    let mut normalized: Vec<McpToolDescriptor> = tools
        .iter()
        .map(|tool| McpToolDescriptor {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: canonicalize_json(&tool.input_schema),
        })
        .collect();
    normalized.sort_by(|left, right| left.name.cmp(&right.name));

    let serialized = serde_json::to_vec(&normalized)?;
    let mut hasher = Sha256::new();
    hasher.update(&serialized);
    Ok(hex::encode(hasher.finalize()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PinRecord {
    pub sha256: String,
    pub tool_count: usize,
    pub pinned_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PinVerdict {
    PinnedNew { sha256: String, tool_count: usize },
    Matched { sha256: String, tool_count: usize },
    Tampered { expected: String, actual: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PinFile {
    servers: BTreeMap<String, PinRecord>,
}

#[derive(Debug, Clone)]
pub struct DigestPinStore {
    path: PathBuf,
    records: BTreeMap<String, PinRecord>,
}

impl DigestPinStore {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, BridgeError> {
        let path_buf = path.as_ref().to_path_buf();
        if !path_buf.is_file() {
            return Ok(Self {
                path: path_buf,
                records: BTreeMap::new(),
            });
        }
        let raw = fs::read_to_string(&path_buf)?;
        if raw.trim().is_empty() {
            return Ok(Self {
                path: path_buf,
                records: BTreeMap::new(),
            });
        }
        let parsed: PinFile = serde_json::from_str(&raw)?;
        Ok(Self {
            path: path_buf,
            records: parsed.servers,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, server_id: &str) -> Option<&PinRecord> {
        self.records.get(server_id)
    }

    pub fn verify_or_pin(
        &mut self,
        server_id: &str,
        tools: &[McpToolDescriptor],
    ) -> Result<PinVerdict, BridgeError> {
        let actual = compute_tools_digest(tools)?;
        if let Some(existing) = self.records.get(server_id) {
            if existing.sha256 == actual {
                return Ok(PinVerdict::Matched {
                    sha256: actual,
                    tool_count: tools.len(),
                });
            }
            return Ok(PinVerdict::Tampered {
                expected: existing.sha256.clone(),
                actual,
            });
        }

        let record = PinRecord {
            sha256: actual.clone(),
            tool_count: tools.len(),
            pinned_at: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339(),
        };
        self.records.insert(server_id.to_string(), record);
        self.save()?;
        Ok(PinVerdict::PinnedNew {
            sha256: actual,
            tool_count: tools.len(),
        })
    }

    pub fn save(&self) -> Result<(), BridgeError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = PinFile {
            servers: self.records.clone(),
        };
        let encoded = serde_json::to_string_pretty(&payload)?;
        fs::write(&self.path, encoded)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn canonical_digest_is_order_independent_and_detects_tampering() {
        let tool_a_first = vec![
            McpToolDescriptor {
                name: "alpha".to_string(),
                description: Some("First tool".to_string()),
                input_schema: json!({
                    "type": "object",
                    "properties": { "z": { "type": "string" }, "a": { "type": "number" } }
                }),
            },
            McpToolDescriptor {
                name: "beta".to_string(),
                description: Some("Second tool".to_string()),
                input_schema: json!({ "type": "object" }),
            },
        ];

        let tool_b_first_different_key_order = vec![
            McpToolDescriptor {
                name: "beta".to_string(),
                description: Some("Second tool".to_string()),
                input_schema: json!({ "type": "object" }),
            },
            McpToolDescriptor {
                name: "alpha".to_string(),
                description: Some("First tool".to_string()),
                input_schema: json!({
                    "properties": { "a": { "type": "number" }, "z": { "type": "string" } },
                    "type": "object"
                }),
            },
        ];

        let digest_one = compute_tools_digest(&tool_a_first).expect("digest one");
        let digest_two =
            compute_tools_digest(&tool_b_first_different_key_order).expect("digest two");
        assert_eq!(digest_one, digest_two);

        let temp_dir = TempDir::new().expect("temp dir");
        let mut store =
            DigestPinStore::load(temp_dir.path().join("pins.json")).expect("load empty store");

        let first = store
            .verify_or_pin("forge-cortex", &tool_a_first)
            .expect("first pin");
        assert!(matches!(first, PinVerdict::PinnedNew { tool_count: 2, .. }));

        let second = store
            .verify_or_pin("forge-cortex", &tool_b_first_different_key_order)
            .expect("second verify");
        assert!(matches!(second, PinVerdict::Matched { tool_count: 2, .. }));

        let mut tampered_tools = tool_a_first;
        tampered_tools[0].description = Some("First tool!".to_string());
        let tampered = store
            .verify_or_pin("forge-cortex", &tampered_tools)
            .expect("tamper check");
        assert!(matches!(tampered, PinVerdict::Tampered { .. }));
    }
}
