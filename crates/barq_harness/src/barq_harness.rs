pub mod diagnostics;
pub mod edit_router;
pub mod error;
pub mod loop_engine;

pub use diagnostics::{
    BreakerDecision, DiagnosticSeverity, DoomLoopBreaker, LspDiagnostic, format_edit_diagnostics,
};
pub use edit_router::{
    EditIntent, EditRoute, HashlineOp, apply_hashline_edits, line_hash, render_hashlines,
    select_edit_route,
};
pub use error::HarnessError;
pub use loop_engine::{EditStepReport, HarnessPhase, HarnessStateMachine, VerifyOutcome};

#[cfg(test)]
mod tests {
    use super::*;
    use barq_router::HardBudgetBreaker;

    #[test]
    fn adaptive_edit_router_selects_expected_strategies() {
        assert_eq!(
            select_edit_route(EditIntent::SymbolRename, 10, 1200),
            EditRoute::LspRename
        );
        assert_eq!(
            select_edit_route(EditIntent::LocalizedPatch, 80, 200),
            EditRoute::Hashline
        );
        assert_eq!(
            select_edit_route(EditIntent::LargeRefactor, 450, 300),
            EditRoute::StructureAwareDiff
        );
        assert_eq!(
            select_edit_route(EditIntent::LargeRefactor, 700, 800),
            EditRoute::FastApply
        );
    }

    #[test]
    fn hashline_edits_apply_atomically_and_reject_stale_hashes() {
        let source = "fn one() {}\nfn two() {}\nfn three() {}\n";
        let line2_hash = line_hash("fn two() {}");
        let rendered = render_hashlines(source);
        assert!(rendered.contains(&format!("2:{line2_hash}|fn two() {{}}")));

        let updated = apply_hashline_edits(
            source,
            &[HashlineOp::Replace {
                line: 2,
                expected_hash: line2_hash,
                new_content: "fn two() -> i32 { 2 }".to_string(),
            }],
        )
        .expect("hashline edit succeeds");
        assert!(updated.contains("fn two() -> i32 { 2 }"));

        // Stale hash fails without mutating.
        let stale = apply_hashline_edits(
            &updated,
            &[HashlineOp::Delete {
                line: 2,
                expected_hash: "0000".to_string(),
            }],
        );
        assert!(matches!(
            stale,
            Err(HarnessError::HashMismatch { line: 2, .. })
        ));
    }

    #[test]
    fn lsp_diagnostics_cap_at_ten_lines_and_trip_on_third_strike() {
        let budget = HardBudgetBreaker::new(1.0, 5.0).expect("budget");
        let mut machine = HarnessStateMachine::new(budget);
        machine.advance(HarnessPhase::Constrain).expect("constrain");
        machine.advance(HarnessPhase::Plan).expect("plan");
        machine.advance(HarnessPhase::Mutate).expect("mutate");

        let mut many_errors = Vec::new();
        for idx in 1..=15 {
            many_errors.push(LspDiagnostic {
                file_path: "src/lib.rs".to_string(),
                line: idx,
                column: 1,
                severity: DiagnosticSeverity::Error,
                code: Some("E0308".to_string()),
                message: "mismatched types".to_string(),
            });
        }
        many_errors.push(LspDiagnostic {
            file_path: "src/other.rs".to_string(),
            line: 1,
            column: 1,
            severity: DiagnosticSeverity::Error,
            code: Some("E0425".to_string()),
            message: "unrelated file error".to_string(),
        });

        let strike1 = machine
            .record_edit_diagnostics("src/lib.rs", &many_errors)
            .expect("strike 1 returns excerpt");
        assert_eq!(strike1.diagnostics_excerpt.lines().count(), 10);
        assert!(!strike1.diagnostics_excerpt.contains("src/other.rs"));

        let strike2 = machine
            .record_edit_diagnostics("src/lib.rs", &many_errors)
            .expect("strike 2 returns excerpt");
        assert!(matches!(
            strike2.breaker,
            BreakerDecision::Recorded { strikes: 2, .. }
        ));

        let strike3 = machine.record_edit_diagnostics("src/lib.rs", &many_errors);
        assert!(matches!(
            strike3,
            Err(HarnessError::DoomLoopTripped { strikes: 3, .. })
        ));
    }

    #[test]
    fn six_phase_harness_blocks_ship_until_verify_passes() {
        let budget = HardBudgetBreaker::new(1.0, 5.0).expect("budget");
        let mut machine = HarnessStateMachine::new(budget);
        machine.advance(HarnessPhase::Constrain).expect("constrain");
        machine.advance(HarnessPhase::Plan).expect("plan");
        machine.advance(HarnessPhase::Mutate).expect("mutate");
        machine.advance(HarnessPhase::Verify).expect("verify");

        machine.record_verify_outcome(VerifyOutcome::Fail);
        assert!(matches!(
            machine.advance(HarnessPhase::Ship),
            Err(HarnessError::VerificationGateBlocked(_))
        ));

        machine.record_verify_outcome(VerifyOutcome::Pass);
        machine
            .advance(HarnessPhase::Ship)
            .expect("ship allowed on pass");
    }
}
