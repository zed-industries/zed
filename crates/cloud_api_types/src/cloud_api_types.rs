mod extension;
pub mod internal_api;
mod known_or_unknown;
mod plan;
mod timestamp;
pub mod websocket_protocol;

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub use crate::extension::*;
pub use crate::known_or_unknown::*;
pub use crate::plan::*;
pub use crate::timestamp::Timestamp;

pub const ZED_SYSTEM_ID_HEADER_NAME: &str = "x-zed-system-id";
pub const SYNCED_SETTINGS_KIND_SETTINGS: &str = "settings";

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct GetAuthenticatedUserResponse {
    pub user: AuthenticatedUser,
    pub feature_flags: Vec<String>,
    #[serde(default)]
    pub organizations: Vec<Organization>,
    #[serde(default)]
    pub default_organization_id: Option<OrganizationId>,
    #[serde(default)]
    pub plans_by_organization: BTreeMap<OrganizationId, KnownOrUnknown<Plan, String>>,
    #[serde(default)]
    pub configuration_by_organization: BTreeMap<OrganizationId, OrganizationConfiguration>,
    pub plan: PlanInfo,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthenticatedUser {
    pub id_v2: String,
    pub legacy_user_id: i32,
    pub metrics_id: String,
    pub username: String,
    pub avatar_url: String,
    pub github_login: String,
    pub name: Option<String>,
    pub is_staff: bool,
    pub accepted_tos_at: Option<Timestamp>,
    pub has_connected_to_collab_once: bool,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Clone, Serialize, Deserialize)]
pub struct OrganizationId(pub Arc<str>);

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Organization {
    pub id: OrganizationId,
    pub name: Arc<str>,
    pub is_personal: bool,
    #[serde(default)]
    pub ui_permissions: OrganizationUiPermissions,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OrganizationUiPermissions {
    #[serde(default)]
    pub can_install_github_app: bool,
    /// Whether the user is an owner or admin, who may update the organization.
    ///
    /// This is also true for the owner of a personal organization.
    #[serde(default)]
    pub can_manage_organization: bool,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct OrganizationConfiguration {
    pub is_zed_model_provider_enabled: bool,
    pub is_agent_thread_feedback_enabled: bool,
    pub is_collaboration_enabled: bool,
    pub edit_prediction: OrganizationEditPredictionConfiguration,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct OrganizationEditPredictionConfiguration {
    pub is_enabled: bool,
    pub is_feedback_enabled: bool,
}

#[derive(Debug, PartialEq, Clone, Serialize, Deserialize)]
pub struct LlmToken(pub String);

#[derive(Debug, PartialEq, Clone, Serialize, Deserialize)]
pub struct CreateLlmTokenBody {
    pub organization_id: OrganizationId,
}

#[derive(Debug, PartialEq, Clone, Serialize, Deserialize)]
pub struct CreateLlmTokenResponse {
    pub token: LlmToken,
}

#[derive(Debug, Default, PartialEq, Clone, Serialize, Deserialize)]
pub struct UpdateSystemSettingsBody {
    pub selected_organization_id: Option<OrganizationId>,
}

#[derive(Debug, Default, PartialEq, Clone, Serialize, Deserialize)]
pub struct SystemSettings {
    pub selected_organization_id: Option<OrganizationId>,
}

/// The document that the hosts of one settings sync group share.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncedSettings {
    /// Grows by one with every accepted write; a write names the version it was made from.
    pub version: u64,
    pub schema_epoch: u64,
    pub doc: serde_json::Value,
    /// JSON pointer of a value to the write that last changed it.
    pub provenance: BTreeMap<String, SyncedSettingsPathProvenance>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedSettingsPathProvenance {
    pub version: u64,
    pub system_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetSyncedSettingsResponse {
    /// `None` when this host has not joined a group.
    pub group_id: Option<String>,
    pub synced_settings: Option<SyncedSettings>,
    /// The last write of this host that the cloud stored, by the id that the host gave it.
    #[serde(default)]
    pub last_upload: Option<SyncedSettingsUpload>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncedSettingsUpload {
    pub id: String,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateSyncedSettingsBody {
    pub kind: String,
    /// The group that `doc` was merged for; the write is refused when the host left it.
    pub group_id: String,
    /// `None` creates the group's document.
    pub base_version: Option<u64>,
    pub schema_epoch: u64,
    pub doc: serde_json::Value,
    /// JSON pointers, `*` matching any one key, of what the group keeps out of the cloud.
    pub exclusions: Vec<String>,
    /// A UUID that the cloud records with the write, for a host whose answer was lost.
    pub upload_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateSyncedSettingsResponse {
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncedSettingsHost {
    pub system_id: String,
    pub label: String,
    pub group_id: String,
    pub last_synced_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListSyncedSettingsHostsResponse {
    pub hosts: Vec<SyncedSettingsHost>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SyncedSettingsGroupTarget {
    Existing { group_id: String },
    New,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinSyncedSettingsGroupBody {
    /// The group that the host is in, `None` for a host in no group: the cloud refuses the
    /// join when the host is elsewhere by then.
    pub from_group_id: Option<String>,
    pub label: String,
    pub group: SyncedSettingsGroupTarget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinSyncedSettingsGroupResponse {
    pub host: SyncedSettingsHost,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateSyncedSettingsHostBody {
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateSyncedSettingsHostResponse {
    pub host: SyncedSettingsHost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedSettingsRevisionSummary {
    pub version: u64,
    pub created_at: Timestamp,
    pub system_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSyncedSettingsHistoryResponse {
    pub group_id: Option<String>,
    pub revisions: Vec<SyncedSettingsRevisionSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncedSettingsRevision {
    pub version: u64,
    pub created_at: Timestamp,
    pub system_id: String,
    pub schema_epoch: u64,
    pub doc: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetSyncedSettingsRevisionResponse {
    pub group_id: String,
    pub revision: SyncedSettingsRevision,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct SubmitAgentThreadFeedbackBody {
    pub organization_id: OrganizationId,
    pub agent: String,
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub rating: String,
    pub thread: serde_json::Value,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct SubmitAgentThreadFeedbackCommentsBody {
    pub organization_id: OrganizationId,
    pub agent: String,
    pub session_id: String,
    pub comments: String,
    pub thread: serde_json::Value,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct SubmitEditPredictionFeedbackBody {
    pub organization_id: OrganizationId,
    pub request_id: String,
    pub rating: String,
    pub inputs: serde_json::Value,
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_output: Option<String>,
    pub feedback: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct SettledEditPrediction {
    pub request_id: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled_editable_region: Option<String>,
    pub ts_error_count_before_prediction: usize,
    pub ts_error_count_after_prediction: usize,
    pub can_collect_data: bool,
    pub is_in_open_source_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_data: Option<SettledEditPredictionSampleData>,
    #[serde(flatten)]
    pub kept_chars: EditPredictionSettledKeptChars,
    pub example: Option<serde_json::Value>,
    pub model_version: Option<String>,
    #[serde(rename = "e2e_latency")]
    pub e2e_latency_ms: u64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct SettledEditPredictionSampleData {
    pub repository_url: Option<String>,
    pub revision: Option<String>,
    /// Note: this is only the uncommitted diff for files in `edit_history`
    /// This is done to avoid excessive memory usage
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted_diff: Option<String>,
    pub editable_path: Arc<Path>,
    pub editable_offset_range: Range<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buffer_diagnostics: Vec<zeta_prompt::ActiveBufferDiagnostic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub editable_context: Vec<zeta_prompt::RelatedFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub future_edit_history_events: Vec<Arc<zeta_prompt::Event>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub navigation_history: Vec<EditPredictionRecentFile>,
    pub edit_events_before_quiescence: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_edit_cursor_offset: Option<usize>,
}

pub const MAX_EDIT_PREDICTION_SETTLED_PER_REQUEST: usize = 32;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct SubmitEditPredictionSettledBatchBody {
    pub predictions: Vec<SettledEditPrediction>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct SubmitEditPredictionSettledResponse {}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct EditPredictionRecentFile {
    pub path: Arc<Path>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_position: Option<usize>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct EditPredictionSettledKeptChars {
    #[serde(rename = "edit_bytes_candidate_new")]
    pub candidate_new: usize,
    #[serde(rename = "edit_bytes_reference_new")]
    pub reference_new: usize,
    #[serde(rename = "edit_bytes_candidate_deleted")]
    pub candidate_deleted: usize,
    #[serde(rename = "edit_bytes_reference_deleted")]
    pub reference_deleted: usize,
    #[serde(rename = "edit_bytes_kept")]
    pub kept: usize,
    #[serde(rename = "edit_bytes_correctly_deleted")]
    pub correctly_deleted: usize,
    #[serde(rename = "edit_bytes_discarded")]
    pub discarded: usize,
    #[serde(rename = "edit_bytes_context")]
    pub context: usize,
    #[serde(rename = "edit_bytes_kept_rate")]
    pub kept_rate: f64,
    #[serde(rename = "edit_bytes_recall_rate")]
    pub recall_rate: f64,
}
