pub mod airgap;
pub mod budget;
pub mod error;
pub mod eval;
pub mod keychain;
pub mod local;
pub mod prompt;

pub use airgap::{
    AirGappedCycleReport, AirGappedSession, InlineEditPrediction, LocalModelProvider,
    LocalPatchProposal,
};
pub use budget::{
    HardBudgetBreaker, ModelRoute, ProviderKind, SkillCarryItem, SkillCarryReport, TurnUsage,
    WorkloadRole, audit_skill_carry, estimate_turn_cost_usd, route_for_role,
};
pub use error::RouterError;
pub use eval::{
    CalibrationOutcome, CalibrationScorecard, CalibrationStatus, EvalSummary, EvalTaskRun,
    HIKMAH_CALIBRATION_MIN_OUTCOMES, evaluate_suite, score_calibration,
};
pub use keychain::{CredentialBackend, LocalVaultFallback, VerifiedCredentialStore};
pub use local::{LocalBackend, LocalInferenceScheduler, ZetaPredictionConfig};
pub use prompt::{
    AssembledPrompt, CacheAuditReport, CacheAuditor, HistoryTurn, PromptAssembler, ToolIndexEntry,
    Zone1StaticPrefix, Zone2AnchoredConstraints, Zone3PrunedHistory, Zone4DynamicTail,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_assembler() -> PromptAssembler {
        PromptAssembler::new(
            Zone1StaticPrefix {
                system_rules: "Follow AGENTS.md and deterministic verification.".to_string(),
                tool_index: vec![
                    ToolIndexEntry {
                        name: "zeta_search".to_string(),
                        compact_signature: "search(query)".to_string(),
                    },
                    ToolIndexEntry {
                        name: "alpha_read".to_string(),
                        compact_signature: "read(path)".to_string(),
                    },
                ],
                repo_map: "crates/barq_bridge, crates/barq_memory, crates/barq_router".to_string(),
            },
            Zone2AnchoredConstraints {
                hikmah_constraints: vec![
                    "Never self-verify model claims".to_string(),
                    "Keep secrets out of ledger".to_string(),
                ],
                handoff_state_md: Some("Goal: Sprint 2 router".to_string()),
                active_spec: Some("specs/sprint-2-harness.md".to_string()),
            },
        )
    }

    #[test]
    fn thirty_turn_session_exceeds_eighty_percent_cache_hit_and_preserves_zone2() {
        let assembler = sample_assembler();
        let mut auditor = CacheAuditor::default();
        let mut history = Zone3PrunedHistory::new(Vec::new());

        for turn_idx in 0..30 {
            history.turns.push(HistoryTurn {
                role: "assistant".to_string(),
                content: format!("Turn {turn_idx} step"),
                tool_stdout: Some("x".repeat(400)),
                tool_verified: true,
            });
            let tail = Zone4DynamicTail {
                user_prompt: format!("Continue task {turn_idx}"),
                timestamp: format!("2026-12-13T10:{turn_idx:02}:00Z"),
            };
            let assembled = assembler.assemble(&mut history, 120, &tail);
            assert!(
                assembled
                    .zone2_text
                    .contains("Never self-verify model claims")
            );
            assert!(assembled.zone2_text.contains("specs/sprint-2-harness.md"));
            auditor.record_turn(&assembled);
        }

        let report = auditor.report();
        assert_eq!(report.total_turns, 30);
        assert_eq!(report.cache_hits, 29);
        assert!(
            report.hit_ratio >= 0.80,
            "expected >= 80% cache hit ratio, got {}",
            report.hit_ratio
        );
        assert!(report.cache_busting_turns.is_empty());
        assert!(history.cleared_tool_outputs > 0 || history.dropped_turns > 0);

        // Mutating Zone 1 must be flagged explicitly as a cache-busting turn.
        let mut busted_assembler = assembler;
        busted_assembler
            .zone1
            .repo_map
            .push_str(", crates/new_crate");
        let tail = Zone4DynamicTail::now("After mutation");
        let busted = busted_assembler.assemble(&mut history, 120, &tail);
        let hit = auditor.record_turn(&busted);
        assert!(!hit);
        assert_eq!(auditor.report().cache_busting_turns, vec![31]);
    }

    #[test]
    fn hard_budget_breaker_stops_before_next_dispatch_and_meters_thinking_tokens() {
        let mut breaker = HardBudgetBreaker::new(0.05, 1.00).expect("valid budget");

        let usage = TurnUsage {
            stage: "mutate".to_string(),
            input_tokens: 2000,
            cached_read_tokens: 1500,
            cache_write_tokens: 0,
            output_tokens: 1000,
            thinking_tokens: 3000,
        };
        let spent = breaker.record_usage(ProviderKind::Anthropic, &usage);
        assert!(spent > 0.05);
        assert_eq!(breaker.total_thinking_tokens, 3000);

        let next_dispatch = breaker.check_before_dispatch(0.001);
        assert!(matches!(
            next_dispatch,
            Err(RouterError::BudgetExceeded { ref scope, .. }) if scope == "per_task"
        ));
    }

    #[test]
    fn skill_audit_and_role_routing_and_local_leases() {
        let skills = [
            ("lean-skill", "short instruction"),
            ("bloated-skill", &"word ".repeat(600)),
        ];
        let audit = audit_skill_carry(&skills, 200).expect("audit succeeds");
        assert_eq!(audit.oversized_skills, vec!["bloated-skill".to_string()]);

        let deep = route_for_role(WorkloadRole::DeepPlanning, false);
        assert!(!deep.allow_weak_retry);
        let airgapped = route_for_role(WorkloadRole::DeepPlanning, true);
        assert_eq!(airgapped.provider, ProviderKind::Local);

        let mut scheduler = LocalInferenceScheduler::new(
            LocalBackend::LlamaCpp {
                endpoint: "http://127.0.0.1:8080".to_string(),
                continuous_batching: true,
            },
            1,
        );
        scheduler.acquire_lease("qwen3-32b").expect("first lease");
        assert!(matches!(
            scheduler.acquire_lease("zeta-2.1"),
            Err(RouterError::LeaseConflict(_))
        ));
        scheduler.release_lease("qwen3-32b");
        scheduler
            .acquire_lease("zeta-2.1")
            .expect("lease after release");
    }

    struct SilentDropBackend;

    impl CredentialBackend for SilentDropBackend {
        fn write(
            &mut self,
            _service: &str,
            _account: &str,
            _secret: &str,
        ) -> Result<(), RouterError> {
            Ok(())
        }

        fn read(&self, _service: &str, _account: &str) -> Result<Option<String>, RouterError> {
            Ok(None)
        }

        fn delete(&mut self, _service: &str, _account: &str) -> Result<(), RouterError> {
            Ok(())
        }
    }

    #[test]
    fn fail_loud_keychain_detects_silent_drop_and_verifies_opt_in_vault() {
        let mut dropping_store = VerifiedCredentialStore::new(SilentDropBackend);
        let drop_res = dropping_store.store_and_verify("barq", "anthropic", "secret-val-123");
        assert!(matches!(
            drop_res,
            Err(RouterError::KeychainVerificationFailed { .. })
        ));

        let temp_dir = tempfile::TempDir::new().expect("temp dir");
        let vault = LocalVaultFallback::open(temp_dir.path().join("vault.json"), "passphrase");
        let mut verified = VerifiedCredentialStore::new(vault);
        verified
            .store_and_verify("barq", "anthropic", "secret-val-123")
            .expect("verified vault write passes readback");
        assert_eq!(
            verified.read("barq", "anthropic").expect("read secret"),
            Some("secret-val-123".to_string())
        );
    }

    #[test]
    fn eval_pass_at_k_pass_pow_k_and_hikmah_brier_ece_calibration() {
        let runs = vec![
            EvalTaskRun {
                task_id: "t1".to_string(),
                attempts: vec![true, true, true],
                cost_usd: 0.02,
            },
            EvalTaskRun {
                task_id: "t2".to_string(),
                attempts: vec![true, false, false],
                cost_usd: 0.04,
            },
        ];
        let summary = evaluate_suite("sha256-pinned-lite", &runs, 3);
        assert_eq!(summary.task_count, 2);
        assert!((summary.pass_at_k - 1.0).abs() < 1e-6);
        assert!((summary.pass_pow_k - ((1.0 + (1.0 / 27.0)) / 2.0)).abs() < 1e-6);

        let few = vec![
            CalibrationOutcome {
                predicted_prob: 0.8,
                observed: true,
            };
            10
        ];
        assert_eq!(score_calibration(&few).status, CalibrationStatus::Anecdotal);

        let mut well_calibrated = Vec::new();
        for idx in 0..60 {
            if idx % 5 == 0 {
                well_calibrated.push(CalibrationOutcome {
                    predicted_prob: 0.2,
                    observed: idx % 25 == 0,
                });
            } else {
                well_calibrated.push(CalibrationOutcome {
                    predicted_prob: 0.8,
                    observed: idx % 10 != 1,
                });
            }
        }
        let scorecard = score_calibration(&well_calibrated);
        assert_eq!(scorecard.outcome_count, 60);
        assert_eq!(scorecard.status, CalibrationStatus::Calibrated);
    }

    struct MockLocalModel;

    impl LocalModelProvider for MockLocalModel {
        fn predict_inline_edit(
            &self,
            model_id: &str,
            file_path: &str,
            prefix: &str,
        ) -> Result<InlineEditPrediction, RouterError> {
            Ok(InlineEditPrediction {
                file_path: file_path.to_string(),
                insert_text: format!("{prefix} -> bool {{ true }}"),
                confidence: 0.94,
                model_id: model_id.to_string(),
            })
        }

        fn propose_patch(
            &self,
            model_id: &str,
            file_path: &str,
            _instruction: &str,
        ) -> Result<LocalPatchProposal, RouterError> {
            Ok(LocalPatchProposal {
                file_path: file_path.to_string(),
                updated_content: "pub fn ok() -> bool { true }\n".to_string(),
                model_id: model_id.to_string(),
            })
        }
    }

    #[test]
    fn air_gapped_local_mode_completes_coding_prediction_and_verification_loop() {
        assert!(matches!(
            AirGappedSession::<MockLocalModel>::assert_local_provider(ProviderKind::Anthropic),
            Err(RouterError::AirGappedEgressDenied { .. })
        ));

        let scheduler = LocalInferenceScheduler::new(
            LocalBackend::AppleMlx {
                endpoint: "http://127.0.0.1:11434".to_string(),
            },
            1,
        );
        let mut session = AirGappedSession::new(scheduler, MockLocalModel);
        let report = session
            .run_coding_and_verify_cycle(
                "src/lib.rs",
                "pub fn ok()",
                "Implement ok() returning true",
                |patch| patch.updated_content.contains("pub fn ok() -> bool"),
            )
            .expect("air-gapped cycle succeeds");
        assert!(report.verification_passed);
        assert_eq!(report.egress_requests_attempted, 0);
        assert_eq!(report.prediction.model_id, "zeta-2.1-local");
    }
}
