use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubprocessKind {
    ForgeKitMcp,
    ConnectorHubMcp,
    MizanAgent,
    CustomMcp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubprocessSpec {
    pub id: String,
    pub kind: SubprocessKind,
    pub command: String,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub enabled: bool,
    pub auto_restart: bool,
    pub startup_timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeConfig {
    pub repo_root: PathBuf,
    pub pin_store_path: PathBuf,
    pub subprocesses: Vec<SubprocessSpec>,
}

impl BridgeConfig {
    pub fn default_for_repo(repo_root: impl Into<PathBuf>) -> Self {
        let root = repo_root.into();
        let pin_store_path = root.join(".barq").join("mcp-pins.json");

        let subprocesses = vec![
            SubprocessSpec {
                id: "forge-cortex".to_string(),
                kind: SubprocessKind::ForgeKitMcp,
                command: "forge".to_string(),
                args: vec!["cortex-mcp".to_string()],
                working_dir: root.clone(),
                env: BTreeMap::new(),
                enabled: true,
                auto_restart: true,
                startup_timeout_ms: 8000,
            },
            SubprocessSpec {
                id: "connector-hub".to_string(),
                kind: SubprocessKind::ConnectorHubMcp,
                command: "connector-hub".to_string(),
                args: vec!["mcp".to_string()],
                working_dir: root.clone(),
                env: BTreeMap::new(),
                enabled: true,
                auto_restart: true,
                startup_timeout_ms: 8000,
            },
            SubprocessSpec {
                id: "mizan".to_string(),
                kind: SubprocessKind::MizanAgent,
                command: "mizan".to_string(),
                args: vec!["serve".to_string()],
                working_dir: root.clone(),
                env: BTreeMap::new(),
                // Out-of-process optional boundary: enabled when installed on PATH or configured explicitly.
                enabled: false,
                auto_restart: false,
                startup_timeout_ms: 10_000,
            },
        ];

        Self {
            repo_root: root,
            pin_store_path,
            subprocesses,
        }
    }
}

