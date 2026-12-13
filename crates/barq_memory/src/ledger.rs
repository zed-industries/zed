use crate::error::BarqMemoryError;
use hikmah_kernel::claims::{ActiveConflict, ClaimConflict};
use hikmah_kernel::ledger::{LedgerHead, MemoryStore, VerifyReport};
use hikmah_kernel::policy::KernelPolicy;
use hikmah_kernel::recall::{RecallQuery, RecallResult};
use hikmah_kernel::secrets::contains_secret;
use hikmah_kernel::trace::{PrivacyClass, Trace, TraceKind};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct HikmahLedger {
    store: MemoryStore,
    path: PathBuf,
}

impl HikmahLedger {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, BarqMemoryError> {
        let path_buf = path.as_ref().to_path_buf();
        let store = MemoryStore::open(&path_buf, KernelPolicy::default())?;
        Ok(Self {
            store,
            path: path_buf,
        })
    }

    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self, BarqMemoryError> {
        let path_buf = path.as_ref().to_path_buf();
        let store = MemoryStore::open_existing(&path_buf, KernelPolicy::default())?;
        Ok(Self {
            store,
            path: path_buf,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn remember(
        &mut self,
        trace: Trace,
    ) -> Result<(Trace, Vec<ClaimConflict>), BarqMemoryError> {
        if contains_secret(&trace.content)
            || trace.claim_value.as_deref().is_some_and(contains_secret)
            || trace.claim_key.as_deref().is_some_and(contains_secret)
        {
            return Err(BarqMemoryError::CredentialRejected {
                location: "hikmah trace".to_string(),
            });
        }
        Ok(self.store.remember(trace)?)
    }

    pub fn remember_fact(
        &mut self,
        kind: TraceKind,
        content: impl Into<String>,
        source: impl Into<String>,
        claim_key: Option<String>,
        claim_value: Option<String>,
    ) -> Result<(Trace, Vec<ClaimConflict>), BarqMemoryError> {
        let mut trace = Trace::new(kind, content, source);
        trace.claim_key = claim_key;
        trace.claim_value = claim_value;
        self.remember(trace)
    }

    pub fn correct_fact(
        &mut self,
        supersedes_id: impl Into<String>,
        kind: TraceKind,
        content: impl Into<String>,
        source: impl Into<String>,
        claim_key: Option<String>,
        claim_value: Option<String>,
    ) -> Result<(Trace, Vec<ClaimConflict>), BarqMemoryError> {
        let mut trace = Trace::new(kind, content, source);
        trace.supersedes = Some(supersedes_id.into());
        trace.claim_key = claim_key;
        trace.claim_value = claim_value;
        self.remember(trace)
    }

    pub fn inspect_active(&self, limit: usize) -> Vec<Trace> {
        self.store
            .active_traces()
            .filter(|trace| trace.privacy != PrivacyClass::Sensitive)
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn verify_ledger(
        &self,
        expected_head: Option<&str>,
    ) -> Result<VerifyReport, BarqMemoryError> {
        Ok(self.store.verify_report(expected_head)?)
    }

    pub fn recall(&self, query_text: impl Into<String>, limit: usize) -> Vec<RecallResult> {
        let mut query = RecallQuery::new(query_text);
        query.limit = limit.max(1);
        self.store.recall(&query)
    }

    pub fn conflicts(&self) -> Vec<ActiveConflict> {
        self.store.active_conflicts()
    }

    pub fn forget(
        &mut self,
        trace_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Result<(), BarqMemoryError> {
        Ok(self.store.purge(trace_id, reason)?)
    }

    pub fn head(&self) -> Option<LedgerHead> {
        self.store.head()
    }

    pub fn record_count(&self) -> usize {
        self.store.record_count()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ForgeLedgerEntry {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ForgeLedgerSnapshot {
    pub directory: PathBuf,
    pub file_count: usize,
    pub entry_count: usize,
    pub entries: Vec<ForgeLedgerEntry>,
}

impl ForgeLedgerSnapshot {
    pub fn read_dir(ledger_dir: impl AsRef<Path>) -> Result<Self, BarqMemoryError> {
        let directory = ledger_dir.as_ref().to_path_buf();
        if !directory.exists() {
            return Ok(Self {
                directory,
                file_count: 0,
                entry_count: 0,
                entries: Vec::new(),
            });
        }

        let mut paths = Vec::new();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() {
                paths.push(path);
            }
        }
        paths.sort();

        let mut file_count = 0usize;
        let mut entries = Vec::new();
        for path in paths {
            let extension = path
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or_default();
            if extension != "jsonl" && extension != "json" {
                continue;
            }
            file_count += 1;
            let raw = fs::read_to_string(&path)?;
            if extension == "jsonl" {
                for line in raw.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(parsed) = serde_json::from_str::<ForgeLedgerEntry>(trimmed) {
                        entries.push(parsed);
                    }
                }
            } else if let Ok(parsed) = serde_json::from_str::<ForgeLedgerEntry>(&raw) {
                entries.push(parsed);
            }
        }

        let entry_count = entries.len();
        Ok(Self {
            directory,
            file_count,
            entry_count,
            entries,
        })
    }
}
