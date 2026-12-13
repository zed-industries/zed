pub mod error;
pub mod ledger;
pub mod state;

pub use error::BarqMemoryError;
pub use hikmah_kernel::claims::{ActiveConflict, ClaimConflict};
pub use hikmah_kernel::ledger::{LedgerHead, VerifyReport};
pub use hikmah_kernel::recall::RecallResult;
pub use hikmah_kernel::trace::{PrivacyClass, Provenance, Trace, TraceKind, TraceStatus};
pub use ledger::{ForgeLedgerEntry, ForgeLedgerSnapshot, HikmahLedger};
pub use state::{DEFAULT_STATE_MAX_BYTES, SessionHandoffState, StateStore};

use hikmah_kernel::KernelError;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryControlConfig {
    pub enabled: bool,
}

impl Default for MemoryControlConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStartContext {
    pub memory_enabled: bool,
    pub handoff_markdown: Option<String>,
    pub recalled_traces: Vec<RecallResult>,
    pub active_conflicts: usize,
    pub rendered_prompt_block: String,
}

#[derive(Debug, Clone)]
pub struct BarqMemory {
    repo_root: PathBuf,
    hikmah_ledger_path: PathBuf,
    forge_ledger_dir: PathBuf,
    state_store: StateStore,
}

impl BarqMemory {
    pub fn for_repo(repo_root: impl AsRef<Path>) -> Self {
        let root = repo_root.as_ref().to_path_buf();
        Self {
            hikmah_ledger_path: root.join(".hikmah").join("memory.jsonl"),
            forge_ledger_dir: root.join(".forge").join("ledger"),
            state_store: StateStore::for_repo(&root),
            repo_root: root,
        }
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn hikmah_ledger_path(&self) -> &Path {
        &self.hikmah_ledger_path
    }

    pub fn state_store(&self) -> &StateStore {
        &self.state_store
    }

    pub fn open_ledger(&self) -> Result<HikmahLedger, BarqMemoryError> {
        HikmahLedger::open(&self.hikmah_ledger_path)
    }

    pub fn open_existing_ledger(&self) -> Result<HikmahLedger, BarqMemoryError> {
        HikmahLedger::open_existing(&self.hikmah_ledger_path)
    }

    pub fn verify_ledger(
        &self,
        expected_head: Option<&str>,
    ) -> Result<VerifyReport, BarqMemoryError> {
        if !self.hikmah_ledger_path.is_file() {
            if let Some(expected) = expected_head {
                return Ok(VerifyReport {
                    ok: false,
                    records: 0,
                    head: None,
                    head_file_checked: false,
                    errors: vec![format!(
                        "hikmah ledger missing at {} while expected head {expected} was provided",
                        self.hikmah_ledger_path.display()
                    )],
                    warnings: Vec::new(),
                    unacknowledged: Vec::new(),
                });
            }
            return Ok(VerifyReport {
                ok: true,
                records: 0,
                head: None,
                head_file_checked: false,
                errors: Vec::new(),
                warnings: vec![format!(
                    "no hikmah ledger initialized yet at {}",
                    self.hikmah_ledger_path.display()
                )],
                unacknowledged: Vec::new(),
            });
        }

        match HikmahLedger::open_existing(&self.hikmah_ledger_path) {
            Ok(ledger) => ledger.verify_ledger(expected_head),
            Err(BarqMemoryError::Kernel(KernelError::Integrity { seq, message })) => {
                Ok(VerifyReport {
                    ok: false,
                    records: 0,
                    head: None,
                    head_file_checked: false,
                    errors: vec![format!("seq {seq}: {message}")],
                    warnings: Vec::new(),
                    unacknowledged: Vec::new(),
                })
            }
            Err(other) => Err(other),
        }
    }

    pub fn read_forge_ledger_snapshot(&self) -> Result<ForgeLedgerSnapshot, BarqMemoryError> {
        ForgeLedgerSnapshot::read_dir(&self.forge_ledger_dir)
    }

    pub fn control_config_path(&self) -> PathBuf {
        self.repo_root.join(".barq").join("memory-config.json")
    }

    pub fn is_memory_enabled(&self) -> Result<bool, BarqMemoryError> {
        if let Ok(raw) = std::env::var("BARQ_MEMORY") {
            if is_memory_disabled_flag(&raw) {
                return Ok(false);
            }
        }
        let path = self.control_config_path();
        if !path.is_file() {
            return Ok(true);
        }
        let raw = fs::read_to_string(&path)?;
        let config: MemoryControlConfig = serde_json::from_str(&raw)?;
        Ok(config.enabled)
    }

    pub fn set_memory_enabled(&self, enabled: bool) -> Result<(), BarqMemoryError> {
        let path = self.control_config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let encoded = serde_json::to_string_pretty(&MemoryControlConfig { enabled })?;
        fs::write(&path, encoded)?;
        Ok(())
    }

    pub fn remember_fact_controlled(
        &self,
        kind: TraceKind,
        content: impl Into<String>,
        source: impl Into<String>,
        claim_key: Option<String>,
        claim_value: Option<String>,
    ) -> Result<(Trace, Vec<ClaimConflict>), BarqMemoryError> {
        if !self.is_memory_enabled()? {
            return Err(BarqMemoryError::MemoryDisabled);
        }
        let mut ledger = self.open_ledger()?;
        ledger.remember_fact(kind, content, source, claim_key, claim_value)
    }

    pub fn correct_fact_controlled(
        &self,
        supersedes_id: impl Into<String>,
        kind: TraceKind,
        content: impl Into<String>,
        source: impl Into<String>,
        claim_key: Option<String>,
        claim_value: Option<String>,
    ) -> Result<(Trace, Vec<ClaimConflict>), BarqMemoryError> {
        if !self.is_memory_enabled()? {
            return Err(BarqMemoryError::MemoryDisabled);
        }
        let mut ledger = self.open_ledger()?;
        ledger.correct_fact(supersedes_id, kind, content, source, claim_key, claim_value)
    }

    pub fn write_state_controlled(
        &self,
        state: &SessionHandoffState,
        max_bytes: usize,
    ) -> Result<PathBuf, BarqMemoryError> {
        if !self.is_memory_enabled()? {
            return Err(BarqMemoryError::MemoryDisabled);
        }
        self.state_store.write(state, max_bytes)
    }

    pub fn inspect_active_controlled(&self, limit: usize) -> Result<Vec<Trace>, BarqMemoryError> {
        if !self.is_memory_enabled()? {
            return Err(BarqMemoryError::MemoryDisabled);
        }
        if !self.hikmah_ledger_path.is_file() {
            return Ok(Vec::new());
        }
        let ledger = self.open_existing_ledger()?;
        Ok(ledger.inspect_active(limit))
    }

    pub fn forget_controlled(
        &self,
        trace_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Result<(), BarqMemoryError> {
        if !self.is_memory_enabled()? {
            return Err(BarqMemoryError::MemoryDisabled);
        }
        let mut ledger = self.open_existing_ledger()?;
        ledger.forget(trace_id, reason)
    }

    pub fn session_start_context(
        &self,
        query_hint: Option<&str>,
        recall_limit: usize,
        max_bytes: usize,
    ) -> Result<SessionStartContext, BarqMemoryError> {
        if !self.is_memory_enabled()? {
            return Ok(SessionStartContext {
                memory_enabled: false,
                handoff_markdown: None,
                recalled_traces: Vec::new(),
                active_conflicts: 0,
                rendered_prompt_block: String::new(),
            });
        }

        let handoff_markdown = self.state_store.read_raw()?.map(|raw| {
            if raw.len() <= max_bytes {
                raw
            } else {
                SessionHandoffState::parse_markdown(&raw)
                    .to_bounded_markdown(max_bytes)
                    .unwrap_or_else(|_| truncate_utf8_bytes(&raw, max_bytes))
            }
        });

        let (recalled_traces, active_conflicts) = if self.hikmah_ledger_path.is_file() {
            let ledger = self.open_existing_ledger()?;
            let query_text = query_hint.unwrap_or("session start architecture goal");
            let recalled = if recall_limit == 0 {
                Vec::new()
            } else {
                ledger.recall(query_text, recall_limit)
            };
            let conflicts = ledger.conflicts().len();
            (recalled, conflicts)
        } else {
            (Vec::new(), 0)
        };

        let mut sections = Vec::new();
        if let Some(handoff) = &handoff_markdown {
            sections.push(handoff.clone());
        }
        if !recalled_traces.is_empty() {
            let mut recall_lines = vec!["## Recalled Memory".to_string()];
            for item in &recalled_traces {
                recall_lines.push(format!(
                    "- [{}] {} (source: {}, score: {:.2})",
                    item.trace_id, item.trace.content, item.trace.provenance.source, item.score
                ));
            }
            sections.push(recall_lines.join("\n"));
        }
        if active_conflicts > 0 {
            sections.push(format!(
                "## Claim Conflicts\n- {active_conflicts} active conflict(s)"
            ));
        }

        let rendered_prompt_block = truncate_utf8_bytes(&sections.join("\n\n"), max_bytes);

        Ok(SessionStartContext {
            memory_enabled: true,
            handoff_markdown,
            recalled_traces,
            active_conflicts,
            rendered_prompt_block,
        })
    }
}

fn is_memory_disabled_flag(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "off" | "0" | "false" | "disabled"
    )
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn ledger_roundtrip_and_tampering_detection() {
        let temp_dir = TempDir::new().expect("temp dir should create");
        let memory = BarqMemory::for_repo(temp_dir.path());

        let mut ledger = memory.open_ledger().expect("ledger should open");
        let (first_trace, first_conflicts) = ledger
            .remember_fact(
                TraceKind::Observation,
                "Barq uses native GPUI rendering",
                "human:juber",
                Some("ui.renderer".to_string()),
                Some("gpui".to_string()),
            )
            .expect("first fact should store");
        assert!(first_conflicts.is_empty());
        assert!(!first_trace.id.is_empty());

        let head = ledger.head().expect("ledger head should exist");
        let report = memory
            .verify_ledger(Some(&head.hash))
            .expect("verify report should succeed");
        assert!(report.ok, "unexpected errors: {:?}", report.errors);
        assert_eq!(report.records, 1);

        let contents = fs::read_to_string(memory.hikmah_ledger_path()).expect("ledger readable");
        let tampered = contents.replace("gpui", "electron");
        fs::write(memory.hikmah_ledger_path(), tampered).expect("tampered write succeeds");

        let tampered_report = memory
            .verify_ledger(None)
            .expect("tampered verify should return report");
        assert!(!tampered_report.ok);
        assert!(!tampered_report.errors.is_empty());
    }

    #[test]
    fn credential_writes_are_rejected_in_ledger_and_state() {
        let temp_dir = TempDir::new().expect("temp dir should create");
        let memory = BarqMemory::for_repo(temp_dir.path());
        let mut ledger = memory.open_ledger().expect("ledger should open");

        let fake_anthropic = ["sk-", "ant-", "api03-secretvalue1234567890"].concat();
        let ledger_result = ledger.remember_fact(
            TraceKind::Constraint,
            format!("key is {fake_anthropic}"),
            "agent:test",
            None,
            None,
        );
        assert!(matches!(
            ledger_result,
            Err(BarqMemoryError::CredentialRejected { .. })
        ));

        let fake_github = ["ghp_", "1234567890abcdefghij1234567890abcdef"].concat();
        let state = SessionHandoffState {
            goal: "Test secret rejection".to_string(),
            next_steps: vec![format!("use token {fake_github}")],
            ..SessionHandoffState::default()
        };
        let state_result = memory.state_store().write(&state, DEFAULT_STATE_MAX_BYTES);
        assert!(matches!(
            state_result,
            Err(BarqMemoryError::CredentialRejected { .. })
        ));
    }

    #[test]
    fn state_md_roundtrip_and_bounded_trimming() {
        let temp_dir = TempDir::new().expect("temp dir should create");
        let memory = BarqMemory::for_repo(temp_dir.path());

        let state = SessionHandoffState {
            goal: "Ship Barq Sprint 0 bridge".to_string(),
            next_steps: vec!["Run scoped cargo test".to_string()],
            gotchas: vec!["Keep Mizan out-of-process".to_string()],
            criteria: vec!["cargo clippy green".to_string()],
            completed: vec![
                "Completed row 1 with verbose details that should trim first".to_string(),
                "Completed row 2 with verbose details that should trim second".to_string(),
                "Completed row 3 kept if space allows".to_string(),
            ],
            handoff_owner: Some("juber".to_string()),
            updated_at: "2026-12-13T00:00:00Z".to_string(),
        };

        memory
            .state_store()
            .write(&state, 260)
            .expect("bounded state write should trim completed rows");

        let reloaded = memory
            .state_store()
            .read()
            .expect("state read succeeds")
            .expect("state exists");
        assert_eq!(reloaded.goal, state.goal);
        assert_eq!(reloaded.next_steps, state.next_steps);
        assert!(reloaded.completed.len() < state.completed.len());
    }

    #[test]
    fn recall_conflicts_and_forget() {
        let temp_dir = TempDir::new().expect("temp dir should create");
        let memory = BarqMemory::for_repo(temp_dir.path());
        let mut ledger = memory.open_ledger().expect("ledger should open");

        let (trace_a, _) = ledger
            .remember_fact(
                TraceKind::Observation,
                "Database port is 5432 in local dev",
                "human:juber",
                Some("db.port".to_string()),
                Some("5432".to_string()),
            )
            .expect("first claim stored");

        let (_trace_b, conflicts) = ledger
            .remember_fact(
                TraceKind::Observation,
                "Database port is 5433 in migration docs",
                "docs:migration",
                Some("db.port".to_string()),
                Some("5433".to_string()),
            )
            .expect("conflicting claim stored");

        assert_eq!(conflicts.len(), 1);
        assert_eq!(ledger.conflicts().len(), 1);

        let recalled = ledger.recall("database port", 5);
        assert!(!recalled.is_empty());

        ledger
            .forget(&trace_a.id, "superseded by migration port")
            .expect("forget should tombstone trace");
        assert!(ledger.conflicts().is_empty());
    }

    #[test]
    fn session_start_injects_state_and_recall_within_bounds() {
        let temp_dir = TempDir::new().expect("temp dir");
        let memory = BarqMemory::for_repo(temp_dir.path());

        let state = SessionHandoffState {
            goal: "Implement Sprint 1 checkpoints".to_string(),
            next_steps: vec!["Add MultiBuffer badges".to_string()],
            ..SessionHandoffState::default()
        };
        memory
            .write_state_controlled(&state, DEFAULT_STATE_MAX_BYTES)
            .expect("state written");

        memory
            .remember_fact_controlled(
                TraceKind::Constraint,
                "Checkpoints must never touch real .git/index",
                "human:juber",
                Some("checkpoint.isolation".to_string()),
                Some("temp-index".to_string()),
            )
            .expect("fact stored");

        let context = memory
            .session_start_context(Some("checkpoints git index"), 4, 1024)
            .expect("session start context");
        assert!(context.memory_enabled);
        assert!(context.handoff_markdown.is_some());
        assert!(!context.recalled_traces.is_empty());
        assert!(context.rendered_prompt_block.len() <= 1024);
        assert!(
            context
                .rendered_prompt_block
                .contains("Implement Sprint 1 checkpoints")
        );
    }

    #[test]
    fn memory_off_means_off_blocks_reads_and_writes() {
        assert!(is_memory_disabled_flag("off"));
        assert!(is_memory_disabled_flag("0"));
        assert!(!is_memory_disabled_flag("on"));

        let temp_dir = TempDir::new().expect("temp dir");
        let memory = BarqMemory::for_repo(temp_dir.path());
        memory
            .remember_fact_controlled(
                TraceKind::Observation,
                "Initial fact before disabling",
                "human:juber",
                None,
                None,
            )
            .expect("initial write succeeds");

        memory.set_memory_enabled(false).expect("disable memory");
        assert!(!memory.is_memory_enabled().expect("check disabled"));

        let session_ctx = memory
            .session_start_context(Some("initial"), 5, 2048)
            .expect("session start succeeds empty");
        assert!(!session_ctx.memory_enabled);
        assert!(session_ctx.handoff_markdown.is_none());
        assert!(session_ctx.recalled_traces.is_empty());
        assert!(session_ctx.rendered_prompt_block.is_empty());

        let write_err = memory.remember_fact_controlled(
            TraceKind::Observation,
            "Should be blocked",
            "agent:test",
            None,
            None,
        );
        assert!(matches!(write_err, Err(BarqMemoryError::MemoryDisabled)));

        let inspect_err = memory.inspect_active_controlled(10);
        assert!(matches!(inspect_err, Err(BarqMemoryError::MemoryDisabled)));
    }

    #[test]
    fn correct_fact_supersedes_old_trace_and_inspect_lists_active() {
        let temp_dir = TempDir::new().expect("temp dir");
        let memory = BarqMemory::for_repo(temp_dir.path());

        let (old_trace, _) = memory
            .remember_fact_controlled(
                TraceKind::Belief,
                "Default timeout is 5s",
                "docs:old",
                Some("http.timeout".to_string()),
                Some("5s".to_string()),
            )
            .expect("old trace");

        let (new_trace, _) = memory
            .correct_fact_controlled(
                &old_trace.id,
                TraceKind::Correction,
                "Default timeout is 15s",
                "human:juber",
                Some("http.timeout".to_string()),
                Some("15s".to_string()),
            )
            .expect("corrected trace");

        let active = memory
            .inspect_active_controlled(10)
            .expect("inspect active");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, new_trace.id);
    }
}
