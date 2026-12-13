use gpui::{Context, IntoElement, ParentElement as _, Render, Styled, Window, div, px, rgb};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowMode {
    QuickEdit,
    SpecDriven,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SprintContractRole {
    Planner,
    Generator,
    Evaluator,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskComplexity {
    pub files_touched: usize,
    pub touches_public_api: bool,
    pub touches_schema_or_db: bool,
    pub touches_auth_or_security: bool,
}

/// Anti-ceremony guardrail: `< 3` files and zero schema/API/auth changes route to direct
/// Quick-Edit mode; larger or structural changes activate full EARS Spec-Driven mode.
pub fn select_workflow_mode(complexity: &TaskComplexity) -> WorkflowMode {
    if complexity.files_touched < 3
        && !complexity.touches_public_api
        && !complexity.touches_schema_or_db
        && !complexity.touches_auth_or_security
    {
        WorkflowMode::QuickEdit
    } else {
        WorkflowMode::SpecDriven
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EarsRequirement {
    pub id: String,
    pub when_condition: String,
    pub system_shall: String,
}

impl EarsRequirement {
    pub fn render(&self) -> String {
        format!(
            "- **{}:** WHEN {}, THE SYSTEM SHALL {}.",
            self.id, self.when_condition, self.system_shall
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SddTaskNode {
    pub id: String,
    pub title: String,
    pub depends_on: Vec<String>,
    pub completed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SddSpecDocument {
    pub feature_name: String,
    pub active_role: SprintContractRole,
    pub requirements: Vec<EarsRequirement>,
    pub non_goals: Vec<String>,
    pub design_interfaces: Vec<String>,
    pub tasks: Vec<SddTaskNode>,
}

impl SddSpecDocument {
    pub fn parallel_waves(&self) -> Vec<Vec<&SddTaskNode>> {
        let mut by_id: BTreeMap<&str, &SddTaskNode> = BTreeMap::new();
        for task in &self.tasks {
            by_id.insert(task.id.as_str(), task);
        }

        let mut scheduled: BTreeSet<&str> = BTreeSet::new();
        let mut waves = Vec::new();

        loop {
            let mut wave: Vec<&SddTaskNode> = self
                .tasks
                .iter()
                .filter(|task| !scheduled.contains(task.id.as_str()))
                .filter(|task| {
                    task.depends_on.iter().all(|dep| {
                        scheduled.contains(dep.as_str()) || !by_id.contains_key(dep.as_str())
                    })
                })
                .collect();

            if wave.is_empty() {
                break;
            }
            wave.sort_by(|left, right| left.id.cmp(&right.id));
            for task in &wave {
                scheduled.insert(task.id.as_str());
            }
            waves.push(wave);
        }

        waves
    }

    pub fn render_requirements_md(&self) -> String {
        let mut lines = vec![
            format!("# {} — Requirements", self.feature_name),
            String::new(),
            "## EARS Requirements".to_string(),
        ];
        for req in &self.requirements {
            lines.push(req.render());
        }
        lines.push(String::new());
        lines.push("## Non-Goals".to_string());
        for non_goal in &self.non_goals {
            lines.push(format!("- {non_goal}"));
        }
        lines.join("\n")
    }

    pub fn render_design_md(&self) -> String {
        let mut lines = vec![
            format!("# {} — Design", self.feature_name),
            String::new(),
            "## Interfaces & Blast Radius".to_string(),
        ];
        for iface in &self.design_interfaces {
            lines.push(format!("- {iface}"));
        }
        lines.join("\n")
    }

    pub fn render_tasks_md(&self) -> String {
        let mut lines = vec![format!("# {} — Parallel Task Waves", self.feature_name)];
        for (wave_idx, wave) in self.parallel_waves().iter().enumerate() {
            lines.push(String::new());
            lines.push(format!("## Wave {}", wave_idx + 1));
            for task in wave {
                let mark = if task.completed { "x" } else { " " };
                lines.push(format!("- [{mark}] {}: {}", task.id, task.title));
            }
        }
        lines.join("\n")
    }

    pub fn write_to_dir(&self, dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("requirements.md"), self.render_requirements_md())?;
        fs::write(dir.join("design.md"), self.render_design_md())?;
        fs::write(dir.join("tasks.md"), self.render_tasks_md())?;
        Ok(())
    }
}

pub struct SddSpecPaneView {
    pub mode: WorkflowMode,
    pub spec: SddSpecDocument,
}

impl SddSpecPaneView {
    pub fn new(complexity: &TaskComplexity, spec: SddSpecDocument) -> Self {
        Self {
            mode: select_workflow_mode(complexity),
            spec,
        }
    }
}

impl Render for SddSpecPaneView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let waves = self.spec.parallel_waves().len();
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(12.0))
            .bg(rgb(0x16181d))
            .text_color(rgb(0xe6edf3))
            .child(format!(
                "SDD Pane: {} | Mode: {:?} | Role: {:?}",
                self.spec.feature_name, self.mode, self.spec.active_role
            ))
            .child(format!(
                "Requirements: {} | Non-Goals: {} | Parallel Waves: {}",
                self.spec.requirements.len(),
                self.spec.non_goals.len(),
                waves
            ))
    }
}
