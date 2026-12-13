use crate::error::RouterError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum LocalBackend {
    LlamaCpp {
        endpoint: String,
        continuous_batching: bool,
    },
    AppleMlx {
        endpoint: String,
    },
    Vllm {
        endpoint: String,
        paged_attention: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ZetaPredictionConfig {
    pub model_id: String,
    pub license: String,
    pub debounce_ms: u64,
    pub subtle_mode_only: bool,
}

impl Default for ZetaPredictionConfig {
    fn default() -> Self {
        Self {
            model_id: "zed-industries/zeta-2.1".to_string(),
            license: "Apache-2.0".to_string(),
            debounce_ms: 85,
            subtle_mode_only: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalInferenceScheduler {
    pub primary_backend: LocalBackend,
    pub zeta: ZetaPredictionConfig,
    pub max_concurrent_models: usize,
    active_leases: BTreeSet<String>,
}

impl LocalInferenceScheduler {
    pub fn new(primary_backend: LocalBackend, max_concurrent_models: usize) -> Self {
        Self {
            primary_backend,
            zeta: ZetaPredictionConfig::default(),
            max_concurrent_models: max_concurrent_models.max(1),
            active_leases: BTreeSet::new(),
        }
    }

    pub fn acquire_lease(&mut self, model_id: &str) -> Result<(), RouterError> {
        if self.active_leases.contains(model_id) {
            return Ok(());
        }
        if self.active_leases.len() >= self.max_concurrent_models {
            return Err(RouterError::LeaseConflict(format!(
                "max concurrent local models ({}) already loaded: {:?}",
                self.max_concurrent_models, self.active_leases
            )));
        }
        self.active_leases.insert(model_id.to_string());
        Ok(())
    }

    pub fn release_lease(&mut self, model_id: &str) {
        self.active_leases.remove(model_id);
    }

    pub fn active_models(&self) -> &BTreeSet<String> {
        &self.active_leases
    }
}
