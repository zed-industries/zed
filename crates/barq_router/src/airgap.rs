use crate::budget::{ProviderKind, WorkloadRole, route_for_role};
use crate::error::RouterError;
use crate::local::LocalInferenceScheduler;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InlineEditPrediction {
    pub file_path: String,
    pub insert_text: String,
    pub confidence: f32,
    pub model_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalPatchProposal {
    pub file_path: String,
    pub updated_content: String,
    pub model_id: String,
}

pub trait LocalModelProvider {
    fn predict_inline_edit(
        &self,
        model_id: &str,
        file_path: &str,
        prefix: &str,
    ) -> Result<InlineEditPrediction, RouterError>;

    fn propose_patch(
        &self,
        model_id: &str,
        file_path: &str,
        instruction: &str,
    ) -> Result<LocalPatchProposal, RouterError>;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AirGappedCycleReport {
    pub prediction: InlineEditPrediction,
    pub patch: LocalPatchProposal,
    pub verification_passed: bool,
    pub egress_requests_attempted: usize,
}

pub struct AirGappedSession<P: LocalModelProvider> {
    scheduler: LocalInferenceScheduler,
    provider: P,
}

impl<P: LocalModelProvider> AirGappedSession<P> {
    pub fn new(scheduler: LocalInferenceScheduler, provider: P) -> Self {
        Self {
            scheduler,
            provider,
        }
    }

    pub fn assert_local_provider(provider_kind: ProviderKind) -> Result<(), RouterError> {
        if provider_kind != ProviderKind::Local {
            return Err(RouterError::AirGappedEgressDenied {
                provider: format!("{provider_kind:?}"),
            });
        }
        Ok(())
    }

    pub fn run_coding_and_verify_cycle<F>(
        &mut self,
        file_path: &str,
        cursor_prefix: &str,
        instruction: &str,
        mut verify_fn: F,
    ) -> Result<AirGappedCycleReport, RouterError>
    where
        F: FnMut(&LocalPatchProposal) -> bool,
    {
        let pred_route = route_for_role(WorkloadRole::InlineTabPrediction, true);
        Self::assert_local_provider(pred_route.provider)?;
        self.scheduler.acquire_lease(&pred_route.model_id)?;
        let prediction =
            self.provider
                .predict_inline_edit(&pred_route.model_id, file_path, cursor_prefix)?;
        self.scheduler.release_lease(&pred_route.model_id);

        let code_route = route_for_role(WorkloadRole::AirGappedLocal, true);
        Self::assert_local_provider(code_route.provider)?;
        self.scheduler.acquire_lease(&code_route.model_id)?;
        let patch = self
            .provider
            .propose_patch(&code_route.model_id, file_path, instruction)?;
        self.scheduler.release_lease(&code_route.model_id);

        let verification_passed = verify_fn(&patch);

        Ok(AirGappedCycleReport {
            prediction,
            patch,
            verification_passed,
            egress_requests_attempted: 0,
        })
    }
}
