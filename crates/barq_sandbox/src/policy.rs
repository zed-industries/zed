use crate::error::SandboxError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxPolicy {
    pub workspace_root: PathBuf,
    pub sandbox_home: PathBuf,
    pub allow_network: bool,
    pub allowed_egress_hosts: BTreeSet<String>,
    pub denied_read_paths: Vec<PathBuf>,
    pub extra_env: BTreeMap<String, String>,
    pub timeout_ms: u64,
}

impl SandboxPolicy {
    pub fn for_workspace(workspace_root: &Path, sandbox_home: &Path) -> Result<Self, SandboxError> {
        fs::create_dir_all(sandbox_home)?;
        let canonical_workspace = fs::canonicalize(workspace_root)?;
        let canonical_home = fs::canonicalize(sandbox_home)?;

        let mut denied_read_paths = Vec::new();
        if let Some(real_home) = std::env::var_os("HOME") {
            let home_path = PathBuf::from(real_home);
            for sensitive in [".ssh", ".aws", ".config/gcloud", ".gnupg"] {
                let candidate = home_path.join(sensitive);
                if candidate.exists() {
                    if let Ok(resolved) = fs::canonicalize(&candidate) {
                        denied_read_paths.push(resolved);
                    }
                }
            }
        }

        Ok(Self {
            workspace_root: canonical_workspace,
            sandbox_home: canonical_home,
            allow_network: false,
            allowed_egress_hosts: BTreeSet::new(),
            denied_read_paths,
            extra_env: BTreeMap::new(),
            timeout_ms: 15_000,
        })
    }

    pub fn check_egress_host(&self, host: &str) -> Result<(), SandboxError> {
        let normalized = host.trim().to_ascii_lowercase();
        if self.allow_network || self.allowed_egress_hosts.contains(&normalized) {
            return Ok(());
        }
        Err(SandboxError::NetworkDenied {
            host: host.to_string(),
        })
    }

    pub fn build_sanitized_env(&self) -> Result<BTreeMap<String, String>, SandboxError> {
        let mut env = BTreeMap::new();
        let path_value = std::env::var("PATH")
            .unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin".to_string());
        env.insert("PATH".to_string(), path_value);
        env.insert(
            "HOME".to_string(),
            self.sandbox_home.to_string_lossy().to_string(),
        );
        env.insert(
            "TMPDIR".to_string(),
            self.sandbox_home.to_string_lossy().to_string(),
        );
        env.insert("LANG".to_string(), "C.UTF-8".to_string());

        for (key, value) in &self.extra_env {
            if is_secret_env_name(key) {
                return Err(SandboxError::SecretEnvRejected(key.clone()));
            }
            env.insert(key.clone(), value.clone());
        }
        Ok(env)
    }

    pub fn protected_write_paths(&self) -> Vec<PathBuf> {
        vec![
            self.workspace_root.join(".git"),
            self.workspace_root.join(".git").join("hooks"),
            self.workspace_root
                .join(".barq")
                .join("sandbox-policy.json"),
        ]
    }
}

pub fn is_secret_env_name(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    upper.contains("KEY")
        || upper.contains("SECRET")
        || upper.contains("TOKEN")
        || upper.contains("PASSWORD")
        || upper.contains("CREDENTIAL")
        || upper.starts_with("AWS_")
        || upper.starts_with("ANTHROPIC_")
        || upper.starts_with("OPENAI_")
        || upper.starts_with("GOOGLE_APPLICATION_")
}
