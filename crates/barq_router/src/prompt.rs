use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::SystemTime;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolIndexEntry {
    pub name: String,
    pub compact_signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Zone1StaticPrefix {
    pub system_rules: String,
    pub tool_index: Vec<ToolIndexEntry>,
    pub repo_map: String,
}

impl Zone1StaticPrefix {
    pub fn render_canonical(&self) -> String {
        let mut sorted_tools = self.tool_index.clone();
        sorted_tools.sort_by(|left, right| left.name.cmp(&right.name));

        let mut lines = vec![
            "## Zone 1: Static Rules".to_string(),
            self.system_rules.clone(),
            String::new(),
            "## Tool Index".to_string(),
        ];
        for tool in &sorted_tools {
            lines.push(format!("- {}: {}", tool.name, tool.compact_signature));
        }
        lines.push(String::new());
        lines.push("## Repo Map".to_string());
        lines.push(self.repo_map.clone());
        lines.join("\n")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Zone2AnchoredConstraints {
    pub hikmah_constraints: Vec<String>,
    pub handoff_state_md: Option<String>,
    pub active_spec: Option<String>,
}

impl Zone2AnchoredConstraints {
    pub fn render_canonical(&self) -> String {
        let mut lines = Vec::new();
        lines.push("## Zone 2: Anchored Constraints".to_string());
        for constraint in &self.hikmah_constraints {
            lines.push(format!("- {constraint}"));
        }
        if let Some(handoff) = &self.handoff_state_md {
            lines.push(String::new());
            lines.push("### Handoff State".to_string());
            lines.push(handoff.clone());
        }
        if let Some(spec) = &self.active_spec {
            lines.push(String::new());
            lines.push("### Active Spec".to_string());
            lines.push(spec.clone());
        }
        lines.join("\n")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryTurn {
    pub role: String,
    pub content: String,
    pub tool_stdout: Option<String>,
    pub tool_verified: bool,
}

impl HistoryTurn {
    pub fn estimated_tokens(&self) -> usize {
        let stdout_chars = self.tool_stdout.as_deref().map_or(0, str::len);
        (self.role.len() + self.content.len() + stdout_chars).div_ceil(4)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Zone3PrunedHistory {
    pub turns: Vec<HistoryTurn>,
    pub dropped_turns: usize,
    pub cleared_tool_outputs: usize,
}

impl Zone3PrunedHistory {
    pub fn new(turns: Vec<HistoryTurn>) -> Self {
        Self {
            turns,
            dropped_turns: 0,
            cleared_tool_outputs: 0,
        }
    }

    pub fn estimated_tokens(&self) -> usize {
        self.turns.iter().map(HistoryTurn::estimated_tokens).sum()
    }

    /// Compacts Zone 3 only (`forge squeeze` discipline), never touching Zone 1 or Zone 2.
    pub fn squeeze_history(&mut self, max_tokens: usize) {
        let mut current_tokens = self.estimated_tokens();
        for turn in &mut self.turns {
            if current_tokens <= max_tokens {
                return;
            }
            if turn.tool_verified && turn.tool_stdout.is_some() {
                let before = turn.estimated_tokens();
                turn.tool_stdout = Some("[verified tool output cleared]".to_string());
                let after = turn.estimated_tokens();
                current_tokens = current_tokens.saturating_sub(before.saturating_sub(after));
                self.cleared_tool_outputs += 1;
            }
        }

        while self.estimated_tokens() > max_tokens && !self.turns.is_empty() {
            self.turns.remove(0);
            self.dropped_turns += 1;
        }
    }

    pub fn render(&self) -> String {
        let mut lines = vec!["## Zone 3: Working History".to_string()];
        if self.dropped_turns > 0 {
            lines.push(format!(
                "[squeezed {} older turn(s), cleared {} verified stdout block(s)]",
                self.dropped_turns, self.cleared_tool_outputs
            ));
        }
        for turn in &self.turns {
            lines.push(format!("[{}] {}", turn.role, turn.content));
            if let Some(stdout) = &turn.tool_stdout {
                lines.push(format!("stdout: {stdout}"));
            }
        }
        lines.join("\n")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Zone4DynamicTail {
    pub user_prompt: String,
    pub timestamp: String,
}

impl Zone4DynamicTail {
    pub fn now(user_prompt: impl Into<String>) -> Self {
        Self {
            user_prompt: user_prompt.into(),
            timestamp: DateTime::<Utc>::from(SystemTime::now()).to_rfc3339(),
        }
    }

    pub fn render(&self) -> String {
        format!(
            "## Zone 4: Current Turn\nTimestamp: {}\n{}",
            self.timestamp, self.user_prompt
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssembledPrompt {
    pub cache_prefix_sha256: String,
    pub cache_prefix_tokens: usize,
    pub total_tokens: usize,
    pub zone1_text: String,
    pub zone2_text: String,
    pub zone3_text: String,
    pub zone4_text: String,
    pub full_text: String,
}

#[derive(Debug, Clone)]
pub struct PromptAssembler {
    pub zone1: Zone1StaticPrefix,
    pub zone2: Zone2AnchoredConstraints,
}

impl PromptAssembler {
    pub fn new(zone1: Zone1StaticPrefix, zone2: Zone2AnchoredConstraints) -> Self {
        Self { zone1, zone2 }
    }

    pub fn assemble(
        &self,
        history: &mut Zone3PrunedHistory,
        max_history_tokens: usize,
        tail: &Zone4DynamicTail,
    ) -> AssembledPrompt {
        history.squeeze_history(max_history_tokens);

        let zone1_text = self.zone1.render_canonical();
        let zone2_text = self.zone2.render_canonical();
        let zone3_text = history.render();
        let zone4_text = tail.render();

        let prefix_combined = format!("{zone1_text}\n\n{zone2_text}");
        let mut hasher = Sha256::new();
        hasher.update(prefix_combined.as_bytes());
        let cache_prefix_sha256 = hex::encode(hasher.finalize());

        let full_text = format!("{prefix_combined}\n\n{zone3_text}\n\n{zone4_text}");
        let cache_prefix_tokens = prefix_combined.len().div_ceil(4);
        let total_tokens = full_text.len().div_ceil(4);

        AssembledPrompt {
            cache_prefix_sha256,
            cache_prefix_tokens,
            total_tokens,
            zone1_text,
            zone2_text,
            zone3_text,
            zone4_text,
            full_text,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CacheAuditReport {
    pub total_turns: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub hit_ratio: f64,
    pub cache_busting_turns: Vec<usize>,
    pub estimated_savings_pct: f64,
}

#[derive(Debug, Default, Clone)]
pub struct CacheAuditor {
    last_prefix_hash: Option<String>,
    total_turns: usize,
    cache_hits: usize,
    cache_misses: usize,
    cache_busting_turns: Vec<usize>,
    uncached_prefix_tokens: usize,
    cached_read_tokens: usize,
}

impl CacheAuditor {
    pub fn record_turn(&mut self, assembled: &AssembledPrompt) -> bool {
        self.total_turns += 1;
        let turn_number = self.total_turns;
        let is_hit = self
            .last_prefix_hash
            .as_deref()
            .is_some_and(|previous| previous == assembled.cache_prefix_sha256);

        self.uncached_prefix_tokens += assembled.cache_prefix_tokens;

        if is_hit {
            self.cache_hits += 1;
            self.cached_read_tokens += assembled.cache_prefix_tokens;
            true
        } else {
            self.cache_misses += 1;
            if self.last_prefix_hash.is_some() {
                self.cache_busting_turns.push(turn_number);
            }
            self.last_prefix_hash = Some(assembled.cache_prefix_sha256.clone());
            false
        }
    }

    pub fn report(&self) -> CacheAuditReport {
        let hit_ratio = if self.total_turns == 0 {
            0.0
        } else {
            self.cache_hits as f64 / self.total_turns as f64
        };
        let estimated_savings_pct = if self.uncached_prefix_tokens == 0 {
            0.0
        } else {
            (self.cached_read_tokens as f64 * 0.90) / self.uncached_prefix_tokens as f64 * 100.0
        };
        CacheAuditReport {
            total_turns: self.total_turns,
            cache_hits: self.cache_hits,
            cache_misses: self.cache_misses,
            hit_ratio,
            cache_busting_turns: self.cache_busting_turns.clone(),
            estimated_savings_pct,
        }
    }
}
