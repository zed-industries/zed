use crate::diagnostics::{
    BreakerDecision, DoomLoopBreaker, LspDiagnostic, format_edit_diagnostics,
};
use crate::error::HarnessError;
use barq_router::HardBudgetBreaker;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HarnessPhase {
    Observe,
    Constrain,
    Plan,
    Mutate,
    Verify,
    Ship,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VerifyOutcome {
    Pass,
    Fail,
    Incomplete,
    NotConfigured,
}

#[derive(Debug, Clone)]
pub struct EditStepReport {
    pub diagnostics_excerpt: String,
    pub breaker: BreakerDecision,
}

#[derive(Debug, Clone)]
pub struct HarnessStateMachine {
    phase: HarnessPhase,
    budget: HardBudgetBreaker,
    breaker: DoomLoopBreaker,
    verify_outcome: Option<VerifyOutcome>,
    breaker_tripped: bool,
}

impl HarnessStateMachine {
    pub fn new(budget: HardBudgetBreaker) -> Self {
        Self {
            phase: HarnessPhase::Observe,
            budget,
            breaker: DoomLoopBreaker::default(),
            verify_outcome: None,
            breaker_tripped: false,
        }
    }

    pub fn phase(&self) -> HarnessPhase {
        self.phase
    }

    pub fn budget(&self) -> &HardBudgetBreaker {
        &self.budget
    }

    pub fn budget_mut(&mut self) -> &mut HardBudgetBreaker {
        &mut self.budget
    }

    pub fn preflight_llm_turn(&self, estimated_cost_usd: f64) -> Result<(), HarnessError> {
        Ok(self.budget.check_before_dispatch(estimated_cost_usd)?)
    }

    pub fn advance(&mut self, next: HarnessPhase) -> Result<(), HarnessError> {
        let valid = matches!(
            (self.phase, next),
            (HarnessPhase::Observe, HarnessPhase::Constrain)
                | (HarnessPhase::Constrain, HarnessPhase::Plan)
                | (HarnessPhase::Plan, HarnessPhase::Mutate)
                | (HarnessPhase::Mutate, HarnessPhase::Verify)
                | (HarnessPhase::Verify, HarnessPhase::Mutate)
                | (HarnessPhase::Verify, HarnessPhase::Ship)
        );
        if !valid {
            return Err(HarnessError::InvalidPhaseTransition {
                from: format!("{:?}", self.phase),
                to: format!("{next:?}"),
            });
        }
        if next == HarnessPhase::Ship {
            if self.breaker_tripped {
                return Err(HarnessError::VerificationGateBlocked(
                    "doom-loop breaker is tripped".to_string(),
                ));
            }
            if self.verify_outcome != Some(VerifyOutcome::Pass) {
                return Err(HarnessError::VerificationGateBlocked(format!(
                    "expected PASS verdict, found {:?}",
                    self.verify_outcome
                )));
            }
        }
        self.phase = next;
        Ok(())
    }

    pub fn record_edit_diagnostics(
        &mut self,
        changed_file: &str,
        diagnostics: &[LspDiagnostic],
    ) -> Result<EditStepReport, HarnessError> {
        let diagnostics_excerpt = format_edit_diagnostics(changed_file, diagnostics, 10);
        let breaker = self.breaker.record_outcome(changed_file, diagnostics);
        if let BreakerDecision::Trip {
            strikes, signature, ..
        } = &breaker
        {
            self.breaker_tripped = true;
            return Err(HarnessError::DoomLoopTripped {
                strikes: *strikes,
                signature: signature.clone(),
            });
        }
        Ok(EditStepReport {
            diagnostics_excerpt,
            breaker,
        })
    }

    pub fn record_verify_outcome(&mut self, outcome: VerifyOutcome) {
        self.verify_outcome = Some(outcome);
    }
}
