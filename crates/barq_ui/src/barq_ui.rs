pub mod cockpit;
pub mod sdd;

pub use cockpit::{
    AgentRunState, BarqCockpitView, CockpitState, ConflictQueueItem, ConflictResolution,
    ExternalControlGate, SpendCacheMeter, WorktreeActionState, WorktreeCard,
};
pub use sdd::{
    EarsRequirement, SddSpecDocument, SddSpecPaneView, SddTaskNode, SprintContractRole,
    TaskComplexity, WorkflowMode, select_workflow_mode,
};

gpui::actions!(
    barq_ui,
    [
        /// Toggle the Barq Cockpit (`forge dash`) panel.
        ToggleBarqCockpit,
        /// Toggle the Spec-Driven Development pane.
        ToggleSddPane,
        /// Pause the active Barq agent loop externally.
        PauseActiveAgent,
        /// Stop the active Barq agent loop externally.
        StopActiveAgent,
    ]
);

/// Initializes Barq UI subsystems and registers keybindings/panels with GPUI `App`.
pub fn init(_cx: &mut gpui::App) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    #[test]
    fn external_control_gate_enforces_stop_pause_and_steer_outside_model() {
        let mut state = CockpitState::default();
        assert!(state.control.can_dispatch_turn());

        state.control.pause();
        assert!(!state.control.can_dispatch_turn());
        state.control.resume().expect("resume from pause");
        assert!(state.control.can_dispatch_turn());

        state.inject_steer("Focus only on barq_router");
        assert_eq!(
            state.drain_steers(),
            vec!["Focus only on barq_router".to_string()]
        );
        assert!(state.drain_steers().is_empty());

        state.control.stop_by_user();
        assert!(!state.control.can_dispatch_turn());
        assert!(state.control.resume().is_err());

        let mut budget_gate = ExternalControlGate::default();
        budget_gate.stop_by_budget();
        assert!(!budget_gate.can_dispatch_turn());
        assert!(budget_gate.resume().is_err());
    }

    #[test]
    fn cockpit_handles_worktree_merge_discard_and_hikmah_conflict_resolution() {
        let mut competing = BTreeMap::new();
        competing.insert("5432".to_string(), vec!["t1".to_string()]);
        competing.insert("5433".to_string(), vec!["t2".to_string()]);

        let mut state = CockpitState {
            worktrees: vec![
                WorktreeCard {
                    task_id: "wt-pass".to_string(),
                    branch_name: "agent/pass".to_string(),
                    port: 41001,
                    verify_verdict: "PASS".to_string(),
                    lean_warning: false,
                    changed_files: vec!["src/lib.rs".to_string()],
                    action_state: WorktreeActionState::Pending,
                },
                WorktreeCard {
                    task_id: "wt-fail".to_string(),
                    branch_name: "agent/fail".to_string(),
                    port: 41002,
                    verify_verdict: "FAIL".to_string(),
                    lean_warning: true,
                    changed_files: vec!["src/bad.rs".to_string()],
                    action_state: WorktreeActionState::Pending,
                },
            ],
            conflicts: vec![ConflictQueueItem {
                claim_key: "db.port".to_string(),
                competing_values: competing,
                resolution: ConflictResolution::Pending,
            }],
            ..CockpitState::default()
        };

        // Failing worktrees cannot be merged via cockpit; only discarded.
        assert!(!state.merge_worktree("wt-fail"));
        assert!(state.discard_worktree("wt-fail"));
        assert!(state.merge_worktree("wt-pass"));

        assert!(state.resolve_conflict(
            "db.port",
            ConflictResolution::AcceptValue {
                value: "5433".to_string()
            }
        ));
        assert!(matches!(
            state.conflicts[0].resolution,
            ConflictResolution::AcceptValue { ref value } if value == "5433"
        ));
    }

    #[test]
    fn sdd_auto_bypass_routes_small_fixes_to_quick_edit_and_complex_changes_to_sdd() {
        let small_fix = TaskComplexity {
            files_touched: 2,
            touches_public_api: false,
            touches_schema_or_db: false,
            touches_auth_or_security: false,
        };
        assert_eq!(select_workflow_mode(&small_fix), WorkflowMode::QuickEdit);

        let schema_change = TaskComplexity {
            files_touched: 1,
            touches_public_api: false,
            touches_schema_or_db: true,
            touches_auth_or_security: false,
        };
        assert_eq!(
            select_workflow_mode(&schema_change),
            WorkflowMode::SpecDriven
        );

        let multi_file = TaskComplexity {
            files_touched: 4,
            touches_public_api: false,
            touches_schema_or_db: false,
            touches_auth_or_security: false,
        };
        assert_eq!(select_workflow_mode(&multi_file), WorkflowMode::SpecDriven);
    }

    #[test]
    fn sdd_generates_ears_requirements_design_and_parallel_wave_tasks_md() {
        let spec = SddSpecDocument {
            feature_name: "Barq Cockpit".to_string(),
            active_role: SprintContractRole::Planner,
            requirements: vec![EarsRequirement {
                id: "REQ-1".to_string(),
                when_condition: "the user clicks Stop".to_string(),
                system_shall: "halt agent dispatch before the next LLM call".to_string(),
            }],
            non_goals: vec!["No arbitrary HTML/XSS extension webviews".to_string()],
            design_interfaces: vec!["ExternalControlGate::stop_by_user".to_string()],
            tasks: vec![
                SddTaskNode {
                    id: "T1".to_string(),
                    title: "Build gate".to_string(),
                    depends_on: Vec::new(),
                    completed: true,
                },
                SddTaskNode {
                    id: "T2".to_string(),
                    title: "Build meters".to_string(),
                    depends_on: Vec::new(),
                    completed: false,
                },
                SddTaskNode {
                    id: "T3".to_string(),
                    title: "Wire GPUI panel".to_string(),
                    depends_on: vec!["T1".to_string(), "T2".to_string()],
                    completed: false,
                },
            ],
        };

        let waves = spec.parallel_waves();
        assert_eq!(waves.len(), 2);
        assert_eq!(waves[0].len(), 2);
        assert_eq!(waves[1].len(), 1);
        assert_eq!(waves[1][0].id, "T3");

        let temp_dir = TempDir::new().expect("temp dir");
        spec.write_to_dir(temp_dir.path()).expect("write sdd files");

        let req_md =
            std::fs::read_to_string(temp_dir.path().join("requirements.md")).expect("req.md");
        let tasks_md = std::fs::read_to_string(temp_dir.path().join("tasks.md")).expect("tasks.md");
        assert!(req_md.contains("WHEN the user clicks Stop, THE SYSTEM SHALL halt agent dispatch"));
        assert!(req_md.contains("## Non-Goals"));
        assert!(tasks_md.contains("## Wave 1"));
        assert!(tasks_md.contains("## Wave 2"));
    }
}
