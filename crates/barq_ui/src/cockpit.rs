use crate::{PauseActiveAgent, StopActiveAgent};
use gpui::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, Styled, Window, div,
    px, rgb,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunState {
    Running,
    Paused,
    StoppedByUser,
    StoppedByBudget,
    Failed(String),
}

/// First-class external control gate enforced strictly outside the model (`forge dash` / Dec 2026
/// governance standards: stop/pause, handoff owner, AI disclosure, no blanket confirmations).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalControlGate {
    pub state: AgentRunState,
    pub handoff_owner: Option<String>,
    pub ai_disclosure: String,
}

impl Default for ExternalControlGate {
    fn default() -> Self {
        Self {
            state: AgentRunState::Running,
            handoff_owner: None,
            ai_disclosure: "AI-assisted proposal — requires deterministic verification".to_string(),
        }
    }
}

impl ExternalControlGate {
    pub fn pause(&mut self) {
        if self.state == AgentRunState::Running {
            self.state = AgentRunState::Paused;
        }
    }

    pub fn resume(&mut self) -> Result<(), &'static str> {
        match self.state {
            AgentRunState::Paused | AgentRunState::Running => {
                self.state = AgentRunState::Running;
                Ok(())
            }
            AgentRunState::StoppedByUser => Err("cannot resume agent stopped by user"),
            AgentRunState::StoppedByBudget => {
                Err("cannot resume agent stopped by hard budget limit")
            }
            AgentRunState::Failed(_) => Err("cannot resume failed agent without explicit reset"),
        }
    }

    pub fn stop_by_user(&mut self) {
        self.state = AgentRunState::StoppedByUser;
    }

    pub fn stop_by_budget(&mut self) {
        self.state = AgentRunState::StoppedByBudget;
    }

    pub fn can_dispatch_turn(&self) -> bool {
        self.state == AgentRunState::Running
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeActionState {
    Pending,
    Merged,
    Discarded,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeCard {
    pub task_id: String,
    pub branch_name: String,
    pub port: u16,
    pub verify_verdict: String,
    pub lean_warning: bool,
    pub changed_files: Vec<String>,
    pub action_state: WorktreeActionState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "resolution", rename_all = "snake_case")]
pub enum ConflictResolution {
    Pending,
    AcceptValue { value: String },
    PurgeAll,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConflictQueueItem {
    pub claim_key: String,
    pub competing_values: BTreeMap<String, Vec<String>>,
    pub resolution: ConflictResolution,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpendCacheMeter {
    pub task_spent_usd: f64,
    pub per_task_limit_usd: f64,
    pub cache_hit_ratio: f64,
    pub thinking_tokens: u64,
}

impl Default for SpendCacheMeter {
    fn default() -> Self {
        Self {
            task_spent_usd: 0.0,
            per_task_limit_usd: 5.0,
            cache_hit_ratio: 0.0,
            thinking_tokens: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CockpitState {
    pub meter: SpendCacheMeter,
    pub control: ExternalControlGate,
    pub worktrees: Vec<WorktreeCard>,
    pub conflicts: Vec<ConflictQueueItem>,
    pub pending_steers: Vec<String>,
}

impl CockpitState {
    pub fn merge_worktree(&mut self, task_id: &str) -> bool {
        if let Some(card) = self.worktrees.iter_mut().find(|card| {
            card.task_id == task_id && card.action_state == WorktreeActionState::Pending
        }) {
            if card.verify_verdict != "PASS" {
                return false;
            }
            card.action_state = WorktreeActionState::Merged;
            true
        } else {
            false
        }
    }

    pub fn discard_worktree(&mut self, task_id: &str) -> bool {
        if let Some(card) = self.worktrees.iter_mut().find(|card| {
            card.task_id == task_id && card.action_state == WorktreeActionState::Pending
        }) {
            card.action_state = WorktreeActionState::Discarded;
            true
        } else {
            false
        }
    }

    pub fn resolve_conflict(&mut self, claim_key: &str, resolution: ConflictResolution) -> bool {
        if let Some(item) = self
            .conflicts
            .iter_mut()
            .find(|item| item.claim_key == claim_key)
        {
            item.resolution = resolution;
            true
        } else {
            false
        }
    }

    pub fn inject_steer(&mut self, instruction: impl Into<String>) {
        let text = instruction.into();
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            self.pending_steers.push(trimmed.to_string());
        }
    }

    pub fn drain_steers(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_steers)
    }
}

pub struct BarqCockpitView {
    pub state: CockpitState,
}

impl BarqCockpitView {
    pub fn new(state: CockpitState) -> Self {
        Self { state }
    }
}

impl Render for BarqCockpitView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .bg(rgb(0x16181d))
            .text_color(rgb(0xe6edf3))
            .on_action(cx.listener(|this, _: &PauseActiveAgent, _window, cx| {
                this.state.control.pause();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &StopActiveAgent, _window, cx| {
                this.state.control.stop_by_user();
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child("Barq Cockpit (forge dash)")
                    .child(format!("{:?}", self.state.control.state)),
            )
            .child(format!(
                "Spend: ${:.4} / ${:.2} | Cache Hit: {:.1}% | Thinking Tokens: {}",
                self.state.meter.task_spent_usd,
                self.state.meter.per_task_limit_usd,
                self.state.meter.cache_hit_ratio * 100.0,
                self.state.meter.thinking_tokens
            ))
            .child(format!("Disclosure: {}", self.state.control.ai_disclosure));

        for card in &self.state.worktrees {
            root = root.child(format!(
                "Worktree {} [{}] port={} verify={} lean_warn={} state={:?}",
                card.task_id,
                card.branch_name,
                card.port,
                card.verify_verdict,
                card.lean_warning,
                card.action_state
            ));
        }

        for conflict in &self.state.conflicts {
            root = root.child(format!(
                "Hikmah Conflict [{}] ({} values) -> {:?}",
                conflict.claim_key,
                conflict.competing_values.len(),
                conflict.resolution
            ));
        }

        for steer in &self.state.pending_steers {
            root = root.child(format!("Steer queued: {steer}"));
        }

        root
    }
}
