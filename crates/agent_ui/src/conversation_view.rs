use acp_thread::{
    AcpThread, AcpThreadEvent, AgentThreadEntry, AssistantMessage, AssistantMessageChunk,
    AuthRequired, ElicitationEntryId, ElicitationStatus, ElicitationStore, ForegroundActivity,
    LoadError, MaxOutputTokensError, MentionUri, PermissionOptionChoice, PermissionOptions,
    PermissionPattern, PermissionRequest, PermissionRequestId, ProtocolErrorInfo, RetryStatus,
    SelectedPermissionOutcome, ThreadStatus, ToolCall, ToolCallContent, ToolCallStatus,
};
use acp_thread::{AgentConnection, ExistingSession, Plan, PlanContent};
use action_log::{ActionLog, ActionLogTelemetry, DiffStats};
use agent::{NativeAgentServer, NoModelConfiguredError, ThreadStore};
use agent_client_protocol::{schema::ProtocolVersion, v2::schema as acp_v2};
#[cfg(test)]
use agent_servers::AgentServerDelegate;
use agent_servers::{AgentServer, GEMINI_TERMINAL_AUTH_METHOD_ID};
use agent_settings::{AgentProfileId, AgentSettings};
use anyhow::{Context as _, Result, anyhow};
#[cfg(feature = "audio")]
use audio::{Audio, Sound};
use buffer_diff::BufferDiff;
use client::zed_urls;
use collections::{HashMap, HashSet, IndexMap};
use editor::scroll::Autoscroll;
use editor::{
    Editor, EditorEvent, EditorMode, MultiBuffer, PathKey, SelectionEffects, SizingBehavior,
};
use file_icons::FileIcons;
use futures::FutureExt as _;
use gpui::{
    Action, Animation, AnimationExt, App, ClickEvent, ClipboardItem, CursorStyle, ElementId, Empty,
    Entity, EventEmitter, FocusHandle, Focusable, Hsla, ListOffset, ListState, ObjectFit,
    ScrollHandle, SharedString, StyledText, Subscription, Task, TextRun, TextStyle, WeakEntity,
    Window, div, ease_in_out, img, linear_color_stop, linear_gradient, list, pulsating_between,
};
use language::{Buffer, Language};
use language_model::{
    LanguageModelCompletionError, ProviderErrorCategory, ZED_CLOUD_PROVIDER_NAME,
};
use markdown::{
    CodeBlockRenderer, CopyButtonVisibility, Markdown, MarkdownElement, MarkdownFont, MarkdownStyle,
};
use parking_lot::{Mutex, RwLock};
use project::{AgentId, AgentServerStore, Project, ProjectEntryId, ProjectPath};

use crate::conversation_view::elicitation::{
    ElicitationCard, ElicitationCardHandlers, ElicitationFocusState, ElicitationFormState,
    ElicitationStepDirection, should_render_elicitation,
};
use crate::message_editor::SessionCapabilities;
use crate::system_notifications::NotificationTag;
use crate::{AgentThreadSource, DEFAULT_THREAD_TITLE, FocusElicitation, resolve_agent_image};
use lru::LruCache;
use rope::Point;
use settings::{NotifyWhenAgentWaiting, Settings as _, SettingsStore};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use std::{rc::Rc, time::Duration};
use terminal_view::terminal_panel::TerminalPanel;
use text::Anchor;
use theme_settings::{AgentBufferFontSize, AgentUiFontSize};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use ui::{
    Callout, CircularProgress, CommonAnimationExt, ContextMenu, ContextMenuEntry, CopyButton,
    DecoratedIcon, DiffStat, Disclosure, Divider, DividerColor, IconDecoration, IconDecorationKind,
    KeyBinding, PopoverMenu, PopoverMenuHandle, TintColor, Tooltip, WithScrollbar, prelude::*,
    right_click_menu,
};
use util::{
    ResultExt, debug_panic, defer,
    paths::{PathStyle, PathWithPosition},
    rel_path::RelPath,
    size::format_file_size,
    time::duration_alt_display,
};
use workspace::{
    CollaboratorId, MultiWorkspace, NewTerminal, PathList, Workspace, path_link::sanitize_path_text,
};
use zed_actions::agent::{Chat, ToggleModelSelector};

use super::config_options::ConfigOptionsView;
use super::entry_view_state::EntryViewState;
use crate::ModeSelector;
use crate::ModelSelectorPopover;
use crate::agent_connection_store::{
    AgentConnectedState, AgentConnectionEntry, AgentConnectionEntryEvent, AgentConnectionStore,
};
use crate::agent_diff::AgentDiff;
use crate::completion_provider::{AgentContextSelection, AvailableSkill};
use crate::entry_view_state::{EntryViewEvent, ViewEvent};
use crate::message_editor::{InputAttempt, MessageEditor, MessageEditorEvent};
use crate::profile_selector::{ProfileProvider, ProfileSelector};

use crate::thread_metadata_store::{ThreadId, ThreadMetadataStore};
use crate::{
    Agent, AgentDiffPane, AgentInitialContent, AgentPanel, AgentPanelEvent, AllowAlways, AllowOnce,
    AuthorizeToolCall, ClearMessageQueue, CycleFavoriteModels, CycleModeSelector,
    CycleThinkingEffort, EditFirstQueuedMessage, ExpandMessageEditor, Follow, KeepAll, NewThread,
    OpenAddContextMenu, OpenAgentDiff, RejectAll, RejectOnce, RemoveFirstQueuedMessage,
    ResetThreadToDefaults, SaveThreadAsDefaults, ScrollOutputLineDown, ScrollOutputLineUp,
    ScrollOutputPageDown, ScrollOutputPageUp, ScrollOutputToBottom, ScrollOutputToNextMessage,
    ScrollOutputToPreviousMessage, ScrollOutputToTop, SendImmediately, SendNextQueuedMessage,
    ToggleFastMode, ToggleProfileSelector, ToggleSteerFirstQueuedMessage, ToggleThinkingEffortMenu,
    ToggleThinkingMode, UndoLastReject,
};

const STOPWATCH_THRESHOLD: Duration = Duration::from_secs(30);
const TOKEN_THRESHOLD: u64 = 250;

pub(crate) const DRAFT_PROMPT_PERSIST_DEBOUNCE: Duration = Duration::from_millis(250);

pub(crate) mod elicitation;
mod message_queue;
mod subagent_card;
mod thread_search_bar;
mod thread_view;
pub use message_queue::*;
pub use thread_view::*;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ThreadFeedback {
    Positive,
    Negative,
}

#[derive(Debug)]
pub(crate) enum ThreadError {
    ZedPaymentRequired,
    DataRetentionConsentRequired,
    Refusal,
    AuthenticationRequired(SharedString),
    RateLimitExceeded {
        provider: SharedString,
    },
    ServerOverloaded {
        provider: SharedString,
    },
    PromptTooLarge,
    NoCredentials {
        provider: SharedString,
    },
    StreamError {
        provider: SharedString,
    },
    AuthenticationFailed {
        provider: SharedString,
    },
    PermissionDenied {
        provider: SharedString,
        message: Option<SharedString>,
    },
    ProviderRejection {
        message: SharedString,
    },
    QuotaExceeded {
        message: SharedString,
    },
    MaxOutputTokens,
    NoModelSelected,
    ApiError {
        provider: SharedString,
    },
    Other {
        message: SharedString,
        acp_error_code: Option<SharedString>,
    },
}

fn agent_error_markdown(
    message: SharedString,
    protocol_version: Option<ProtocolVersion>,
    cx: &mut App,
) -> Entity<Markdown> {
    cx.new(|cx| match protocol_version {
        Some(ProtocolVersion::V2) => Markdown::new_text(message, cx),
        _ => Markdown::new(message, None, None, cx),
    })
}

impl From<anyhow::Error> for ThreadError {
    fn from(error: anyhow::Error) -> Self {
        Self::from(&error)
    }
}

impl From<&anyhow::Error> for ThreadError {
    fn from(error: &anyhow::Error) -> Self {
        let protocol_error = ProtocolErrorInfo::from_error(error);
        if error.is::<MaxOutputTokensError>() {
            Self::MaxOutputTokens
        } else if error.is::<NoModelConfiguredError>() {
            Self::NoModelSelected
        } else if let Some(auth_error) = AuthRequired::from_error(error) {
            Self::AuthenticationRequired(
                auth_error
                    .description
                    .clone()
                    .unwrap_or_else(|| auth_error.to_string())
                    .into(),
            )
        } else if let Some(lm_error) = error.downcast_ref::<LanguageModelCompletionError>() {
            use LanguageModelCompletionError::*;
            match lm_error {
                ProviderRejection {
                    provider,
                    message,
                    category,
                    ..
                } => match category {
                    ProviderErrorCategory::RateLimit => Self::RateLimitExceeded {
                        provider: provider.to_string().into(),
                    },
                    ProviderErrorCategory::Overloaded => Self::ServerOverloaded {
                        provider: provider.to_string().into(),
                    },
                    ProviderErrorCategory::PromptTooLarge { .. } => Self::PromptTooLarge,
                    ProviderErrorCategory::PaymentRequired
                        if provider == &ZED_CLOUD_PROVIDER_NAME =>
                    {
                        Self::ZedPaymentRequired
                    }
                    ProviderErrorCategory::Authentication => Self::AuthenticationFailed {
                        provider: provider.to_string().into(),
                    },
                    ProviderErrorCategory::Permission => Self::PermissionDenied {
                        provider: provider.to_string().into(),
                        message: Some(message.clone().into()),
                    },
                    ProviderErrorCategory::EndpointNotFound => Self::ApiError {
                        provider: provider.to_string().into(),
                    },
                    ProviderErrorCategory::InvalidEncryptedContent
                    | ProviderErrorCategory::ContentPolicy
                    | ProviderErrorCategory::PaymentRequired
                    | ProviderErrorCategory::InvalidRequest
                    | ProviderErrorCategory::Conflict
                    | ProviderErrorCategory::Timeout
                    | ProviderErrorCategory::InternalServer
                    | ProviderErrorCategory::Other => Self::ProviderRejection {
                        message: message.clone().into(),
                    },
                },
                NoApiKey { provider } => Self::NoCredentials {
                    provider: provider.to_string().into(),
                },
                StreamEndedUnexpectedly { provider }
                | ApiReadResponseError { provider, .. }
                | DeserializeResponse { provider, .. }
                | HttpSend { provider, .. } => Self::StreamError {
                    provider: provider.to_string().into(),
                },
                DataRetentionConsentRequired { .. } => Self::DataRetentionConsentRequired,
                _ => {
                    let message: SharedString = format!("{:#}", error).into();
                    Self::Other {
                        message,
                        acp_error_code: None,
                    }
                }
            }
        } else if let Some(quota_error) =
            protocol_error.filter(|error| error.code == i32::from(acp_v2::ErrorCode::QuotaExceeded))
        {
            let mut message = quota_error.message.to_owned();
            if let Some(resets_at) = quota_error
                .data
                .and_then(|data| data.get("resetsAt")?.as_str())
                .and_then(|resets_at| OffsetDateTime::parse(resets_at, &Rfc3339).log_err())
            {
                let resets_at = time_format::format_localized_timestamp(
                    resets_at,
                    OffsetDateTime::now_utc(),
                    UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
                    time_format::TimestampFormat::EnhancedAbsolute,
                );
                message.push_str(&format!("\nResets: {resets_at}"));
            }
            Self::QuotaExceeded {
                message: message.into(),
            }
        } else {
            let message: SharedString = format!("{:#}", error).into();

            let acp_error_code =
                protocol_error.map(|error| SharedString::from(error.code.to_string()));

            Self::Other {
                message,
                acp_error_code,
            }
        }
    }
}

impl ProfileProvider for Entity<agent::Thread> {
    fn profile_id(&self, cx: &App) -> AgentProfileId {
        self.read(cx).profile().clone()
    }

    fn set_profile(&self, profile_id: AgentProfileId, cx: &mut App) {
        self.update(cx, |thread, cx| {
            // Apply the profile and let the thread swap to its default model.
            thread.set_profile(profile_id, cx);
        });
    }

    fn profiles_supported(&self, cx: &App) -> bool {
        self.read(cx)
            .model()
            .is_some_and(|model| model.supports_tools())
    }

    fn model_selected(&self, cx: &App) -> bool {
        self.read(cx).model().is_some()
    }

    fn pick_profile(&self, profile_id: AgentProfileId, thread_only: bool, cx: &mut App) {
        self.update(cx, |thread, cx| {
            if thread_only {
                thread.mark_thread_only(cx);
            }
            thread.set_profile(profile_id, cx);
            thread.save_default_profile(cx);
        });
    }

    fn is_restricted(&self, cx: &App) -> bool {
        project::trusted_worktrees::TrustedWorktrees::has_restricted_worktrees(
            &self.read(cx).project().read(cx).worktree_store(),
            cx,
        )
    }

    fn profile_downgraded(&self, cx: &App) -> bool {
        self.read(cx).profile_was_downgraded()
    }
}

#[derive(Default)]
pub(crate) struct Conversation {
    threads: HashMap<acp_v2::SessionId, Entity<AcpThread>>,
    permission_requests: IndexMap<acp_v2::SessionId, Vec<PermissionRequestId>>,
    permission_selections: HashMap<PermissionRequestId, thread_view::PermissionSelection>,
    elicitation_requests: IndexMap<acp_v2::SessionId, Vec<ElicitationEntryId>>,
    subscriptions: Vec<Subscription>,
    updated_at: Option<Instant>,
}

impl Conversation {
    pub fn register_thread(&mut self, thread: Entity<AcpThread>, cx: &mut Context<Self>) {
        let thread_state = thread.read(cx);
        let session_id = thread_state.session_id().clone();
        for request in thread_state.pending_permission_requests() {
            self.add_permission_request(&session_id, &request.id);
        }

        let subscription = cx.subscribe(&thread, {
            let session_id = session_id.clone();
            move |this, _thread, event, cx| {
                match event {
                    AcpThreadEvent::NoticesUpdated => return,
                    AcpThreadEvent::ToolAuthorizationRequested(id) => {
                        this.add_permission_request(&session_id, id);
                        cx.notify();
                    }
                    AcpThreadEvent::ToolAuthorizationReceived(id) => {
                        this.permission_selections.remove(id);
                        if let Some(requests) = this.permission_requests.get_mut(&session_id) {
                            requests.retain(|request_id| request_id != id);
                            if requests.is_empty() {
                                this.permission_requests.shift_remove(&session_id);
                            }
                        }
                        cx.notify();
                    }
                    AcpThreadEvent::ElicitationRequested(id) => {
                        this.elicitation_requests
                            .entry(session_id.clone())
                            .or_default()
                            .push(id.clone());
                    }
                    AcpThreadEvent::ElicitationResponded(id) => {
                        if let Some(elicitations) = this.elicitation_requests.get_mut(&session_id) {
                            elicitations.retain(|elicitation_id| elicitation_id != id);
                            if elicitations.is_empty() {
                                this.elicitation_requests.shift_remove(&session_id);
                            }
                        }
                    }
                    AcpThreadEvent::NewEntry
                    | AcpThreadEvent::ActivityConfirmedIdle
                    | AcpThreadEvent::StatusChanged
                    | AcpThreadEvent::SubmissionUpdated(_)
                    | AcpThreadEvent::TitleUpdated
                    | AcpThreadEvent::TokenUsageUpdated(_)
                    | AcpThreadEvent::EntryUpdated(_)
                    | AcpThreadEvent::EntriesRemoved(_)
                    | AcpThreadEvent::Retry(_)
                    | AcpThreadEvent::SubagentSpawned(_)
                    | AcpThreadEvent::SubagentAssociationUpdated
                    | AcpThreadEvent::Stopped { .. }
                    | AcpThreadEvent::Error
                    | AcpThreadEvent::ConnectionLost
                    | AcpThreadEvent::LoadError(_)
                    | AcpThreadEvent::PromptCapabilitiesUpdated
                    | AcpThreadEvent::Refusal
                    | AcpThreadEvent::AvailableCommandsUpdated(_)
                    | AcpThreadEvent::ModeUpdated(_)
                    | AcpThreadEvent::ConfigOptionsUpdated(_)
                    | AcpThreadEvent::WorkingDirectoriesUpdated
                    | AcpThreadEvent::PromptUpdated => {}
                }
                this.updated_at = Some(Instant::now());
            }
        });
        self.subscriptions.push(subscription);
        self.threads.insert(session_id, thread);
        cx.notify();
    }

    fn set_permission_choice(
        &mut self,
        session_id: &acp_v2::SessionId,
        request_id: PermissionRequestId,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if self
            .permission_request(session_id, request_id, cx)
            .and_then(PermissionRequest::legacy_options)
            .is_none()
        {
            return;
        }
        self.permission_selections
            .insert(request_id, thread_view::PermissionSelection::Choice(index));
        cx.notify();
    }

    fn toggle_permission_pattern(
        &mut self,
        session_id: &acp_v2::SessionId,
        request_id: PermissionRequestId,
        pattern_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(PermissionOptions::DropdownWithPatterns { patterns, .. }) = self
            .permission_request(session_id, request_id, cx)
            .and_then(PermissionRequest::legacy_options)
        else {
            return;
        };
        if pattern_index >= patterns.len() {
            return;
        }
        match self.permission_selections.get_mut(&request_id) {
            Some(selection @ thread_view::PermissionSelection::SelectedPatterns(_)) => {
                selection.toggle_pattern(pattern_index);
                if !selection.has_any_checked_patterns() {
                    self.permission_selections.remove(&request_id);
                }
            }
            _ => {
                self.permission_selections.insert(
                    request_id,
                    thread_view::PermissionSelection::SelectedPatterns(vec![pattern_index]),
                );
            }
        }
        cx.notify();
    }

    fn add_permission_request(
        &mut self,
        session_id: &acp_v2::SessionId,
        request_id: &PermissionRequestId,
    ) {
        let requests = self
            .permission_requests
            .entry(session_id.clone())
            .or_default();
        if !requests.contains(request_id) {
            requests.push(*request_id);
        }
    }

    fn permission_request<'a>(
        &'a self,
        session_id: &acp_v2::SessionId,
        request_id: PermissionRequestId,
        cx: &'a App,
    ) -> Option<&'a PermissionRequest> {
        self.threads
            .get(session_id)?
            .read(cx)
            .permission_request(request_id)
    }

    fn pending_permission_request_for_session<'a>(
        &'a self,
        session_id: &acp_v2::SessionId,
        cx: &'a App,
    ) -> Option<&'a PermissionRequest> {
        self.permission_requests
            .get(session_id)?
            .iter()
            .find_map(|id| self.permission_request(session_id, *id, cx))
    }

    fn pending_permission_request<'a>(
        &'a self,
        session_id: &acp_v2::SessionId,
        cx: &'a App,
    ) -> Option<(acp_v2::SessionId, &'a PermissionRequest)> {
        if self
            .threads
            .get(session_id)?
            .read(cx)
            .parent_session_id()
            .is_some()
        {
            return Some((
                session_id.clone(),
                self.pending_permission_request_for_session(session_id, cx)?,
            ));
        }
        self.permission_requests.keys().find_map(|session_id| {
            Some((
                session_id.clone(),
                self.pending_permission_request_for_session(session_id, cx)?,
            ))
        })
    }

    pub fn pending_tool_call<'a>(
        &'a self,
        session_id: &acp_v2::SessionId,
        cx: &'a App,
    ) -> Option<(acp_v2::SessionId, acp_v2::ToolCallId, &'a PermissionOptions)> {
        let (result_session_id, request) = self.pending_permission_request(session_id, cx)?;
        Some((
            result_session_id,
            request.legacy_tool_call_id()?.clone(),
            request.legacy_options()?,
        ))
    }

    pub(crate) fn thread(&self, session_id: &acp_v2::SessionId) -> Option<&Entity<AcpThread>> {
        self.threads.get(session_id)
    }

    pub fn subagents_awaiting_permission(&self, cx: &App) -> Vec<(acp_v2::SessionId, usize)> {
        self.permission_requests
            .iter()
            .filter_map(|(session_id, _)| {
                let thread = self.threads.get(session_id)?;
                let count = self.pending_tool_call_count_for_session(session_id, cx);
                if thread.read(cx).parent_session_id().is_some() && count > 0 {
                    Some((session_id.clone(), count))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns the first pending tool call request for exactly `session_id`.
    /// Unlike `pending_tool_call`, this does not use the global FIFO pending
    /// request for non-subagent sessions.
    pub fn pending_tool_call_for_session(
        &self,
        session_id: &acp_v2::SessionId,
        cx: &App,
    ) -> Option<acp_v2::ToolCallId> {
        Some(
            self.pending_permission_request_for_session(session_id, cx)?
                .legacy_tool_call_id()?
                .clone(),
        )
    }

    pub fn pending_tool_call_count_for_session(
        &self,
        session_id: &acp_v2::SessionId,
        cx: &App,
    ) -> usize {
        self.permission_requests
            .get(session_id)
            .map(|ids| {
                ids.iter()
                    .filter(|id| {
                        self.permission_request(session_id, **id, cx)
                            .is_some_and(|request| request.legacy_tool_call_id().is_some())
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    pub fn respond_to_elicitation(
        &mut self,
        session_id: acp_v2::SessionId,
        elicitation_id: ElicitationEntryId,
        response: acp_v2::CreateElicitationResponse,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let thread = self.threads.get(&session_id)?.clone();
        thread.update(cx, |thread, cx| {
            thread.respond_to_elicitation(&elicitation_id, response, cx);
        });
        Some(())
    }

    pub fn authorize_pending_tool_call(
        &mut self,
        session_id: &acp_v2::SessionId,
        kind: acp_v2::PermissionOptionKind,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let (authorize_session_id, request) = self.pending_permission_request(session_id, cx)?;
        let option = permission_option_for_action(request.legacy_options()?, kind)?;
        self.authorize_permission_request(
            authorize_session_id,
            request.id,
            SelectedPermissionOutcome::new(option.option_id.clone(), option.kind.clone()),
            cx,
        );
        Some(())
    }

    pub fn authorize_with_granularity(
        &mut self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        is_allow: bool,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let request = self.permission_request(&session_id, request_id, cx)?;
        let outcome = resolve_outcome_from_selection(
            request.legacy_options()?,
            self.permission_selections.get(&request_id),
            is_allow,
        )?;
        self.authorize_permission_request(session_id, request_id, outcome, cx);
        Some(())
    }

    #[cfg(test)]
    fn authorize_tool_call(
        &mut self,
        session_id: acp_v2::SessionId,
        tool_call_id: acp_v2::ToolCallId,
        outcome: SelectedPermissionOutcome,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = self
            .threads
            .get(&session_id)
            .and_then(|thread| thread.read(cx).permission_request_for_tool(&tool_call_id))
        else {
            return;
        };
        self.authorize_permission_request(session_id, request.id, outcome, cx);
    }

    pub fn authorize_permission_request(
        &mut self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        outcome: SelectedPermissionOutcome,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.threads.get(&session_id) else {
            return;
        };
        if thread
            .read(cx)
            .permission_request(request_id)
            .and_then(PermissionRequest::legacy_options)
            .is_none()
        {
            return;
        }
        let agent_telemetry_id = thread.read(cx).connection().telemetry_id();
        let session_id = thread.read(cx).session_id().clone();

        telemetry::event!(
            "Agent Tool Call Authorized",
            agent = agent_telemetry_id,
            session = session_id,
            option = outcome.option_kind
        );

        thread.update(cx, |thread, cx| {
            thread.authorize_permission_request(request_id, outcome, cx);
        });
        cx.notify();
    }

    fn select_permission_option(
        &mut self,
        session_id: &acp_v2::SessionId,
        request_id: PermissionRequestId,
        option_id: acp_v2::PermissionOptionId,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.threads.get(session_id) else {
            return;
        };
        thread.update(cx, |thread, cx| {
            thread.select_permission_option(request_id, option_id, cx);
        });
        cx.notify();
    }

    fn cancel_permission_request(
        &mut self,
        session_id: &acp_v2::SessionId,
        request_id: PermissionRequestId,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.threads.get(session_id) else {
            return;
        };
        thread.update(cx, |thread, cx| {
            thread.cancel_permission_request(request_id, cx);
        });
        cx.notify();
    }

    fn set_work_dirs(&mut self, work_dirs: PathList, cx: &mut Context<Self>) {
        for thread in self.threads.values() {
            thread.update(cx, |thread, cx| {
                thread.set_work_dirs(work_dirs.clone(), cx);
            });
        }
    }
}

pub(crate) struct RootThreadUpdated;

impl EventEmitter<RootThreadUpdated> for ConversationView {}

fn permission_option_for_action(
    options: &PermissionOptions,
    kind: acp_v2::PermissionOptionKind,
) -> Option<&acp_v2::PermissionOption> {
    if kind == acp_v2::PermissionOptionKind::AllowAlways
        && let PermissionOptions::Flat(options) = options
        && let Some(option) = options.iter().find(|option| {
            option.option_id.0.as_ref() == acp_thread::SandboxPermission::AllowAlways.as_id()
        })
    {
        return Some(option);
    }

    options.first_option_of_kind(kind)
}

pub struct StateChange;

impl EventEmitter<StateChange> for ConversationView {}

fn resolve_outcome_from_selection(
    options: &PermissionOptions,
    selection: Option<&thread_view::PermissionSelection>,
    is_allow: bool,
) -> Option<SelectedPermissionOutcome> {
    let choices = match options {
        PermissionOptions::Dropdown(choices) => choices.as_slice(),
        PermissionOptions::DropdownWithPatterns { choices, .. } => choices.as_slice(),
        PermissionOptions::Flat(_) => {
            let kind = if is_allow {
                acp_v2::PermissionOptionKind::AllowOnce
            } else {
                acp_v2::PermissionOptionKind::RejectOnce
            };
            let option = options.first_option_of_kind(kind)?;
            return Some(SelectedPermissionOutcome::new(
                option.option_id.clone(),
                option.kind.clone(),
            ));
        }
    };

    // When in per-command pattern mode, use the checked patterns.
    if let Some(thread_view::PermissionSelection::SelectedPatterns(checked)) = selection {
        if let Some(outcome) = options.build_outcome_for_checked_patterns(checked, is_allow) {
            return Some(outcome);
        }
    }

    // Use the selected granularity choice ("Always for terminal" or "Only this time").
    let selected_index = selection
        .and_then(|s| s.choice_index())
        .unwrap_or_else(|| choices.len().saturating_sub(1));
    let selected_choice = choices.get(selected_index).or(choices.last())?;
    Some(selected_choice.build_outcome(is_allow))
}

fn subagent_sessions_referenced_by_tool_calls(
    thread: &AcpThread,
) -> impl Iterator<Item = &acp_v2::SessionId> {
    thread.entries().iter().filter_map(|entry| match entry {
        AgentThreadEntry::ToolCall(call) => call
            .subagent_session_info
            .as_ref()
            .map(|info| &info.session_id),
        _ => None,
    })
}

fn affects_thread_metadata(event: &AcpThreadEvent) -> bool {
    match event {
        AcpThreadEvent::NewEntry
        | AcpThreadEvent::TitleUpdated
        | AcpThreadEvent::ToolAuthorizationRequested(_)
        | AcpThreadEvent::ToolAuthorizationReceived(_)
        | AcpThreadEvent::ElicitationRequested(_)
        | AcpThreadEvent::ElicitationResponded(_)
        | AcpThreadEvent::Stopped { .. }
        | AcpThreadEvent::Error
        | AcpThreadEvent::ConnectionLost
        | AcpThreadEvent::LoadError(_)
        | AcpThreadEvent::Refusal
        | AcpThreadEvent::WorkingDirectoriesUpdated => true,
        // --
        AcpThreadEvent::EntryUpdated(_)
        | AcpThreadEvent::ActivityConfirmedIdle
        | AcpThreadEvent::StatusChanged
        | AcpThreadEvent::SubmissionUpdated(_)
        | AcpThreadEvent::EntriesRemoved(_)
        | AcpThreadEvent::Retry(_)
        | AcpThreadEvent::TokenUsageUpdated(_)
        | AcpThreadEvent::PromptCapabilitiesUpdated
        | AcpThreadEvent::AvailableCommandsUpdated(_)
        | AcpThreadEvent::ModeUpdated(_)
        | AcpThreadEvent::ConfigOptionsUpdated(_)
        | AcpThreadEvent::SubagentSpawned(_)
        | AcpThreadEvent::SubagentAssociationUpdated
        | AcpThreadEvent::NoticesUpdated
        | AcpThreadEvent::PromptUpdated => false,
    }
}

pub enum AcpServerViewEvent {
    ActiveThreadChanged,
}

impl EventEmitter<AcpServerViewEvent> for ConversationView {}

pub struct ConversationView {
    agent: Rc<dyn AgentServer>,
    connection_store: Entity<AgentConnectionStore>,
    connection_key: Agent,
    agent_server_store: Entity<AgentServerStore>,
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    thread_store: Option<Entity<ThreadStore>>,
    pub(crate) thread_id: ThreadId,
    pub(crate) root_session_id: Option<acp_v2::SessionId>,
    server_state: ServerState,
    recovery: Option<ThreadRecovery>,
    saved_submissions: Vec<SavedSubmission>,
    pending_selections: Vec<AgentContextSelection>,
    focus_handle: FocusHandle,
    notification_tag: Option<NotificationTag>,
    notification_for_action: bool,
    notification_subscriptions: Vec<Subscription>,
    auth_task: Option<Task<()>>,
    loading_status: Option<SharedString>,
    /// When settings change, use this to see if the theme has changed (which
    /// causes mermaid diagrams to re-render).
    last_theme_id: Option<String>,
    draft_prompt_persist_task: Option<Task<()>>,
    /// Cache + worktree snapshot for resolving paths in markdown code spans.
    /// Shared with the child [`ThreadView`] when one is constructed.
    pub(crate) code_span_resolver: AgentCodeSpanResolver,
    request_elicitation_form_states: HashMap<ElicitationEntryId, ElicitationFormState>,
    request_elicitation_focus_states: HashMap<ElicitationEntryId, ElicitationFocusState>,
    _subscriptions: Vec<Subscription>,
}

impl ConversationView {
    fn agent_display_name(&self, connection: &dyn AgentConnection, cx: &App) -> SharedString {
        let id = self.agent.agent_id();
        self.agent_server_store
            .read(cx)
            .agent_display_name(&id)
            .or_else(|| connection.agent_display_name().map(SharedString::from))
            .unwrap_or(id.0)
    }

    pub fn has_auth_methods(&self) -> bool {
        self.as_connected().map_or(false, |connected| {
            connected
                .connection
                .auth_methods()
                .iter()
                .any(acp_thread::auth_methods::is_supported)
        })
    }

    pub fn supports_logout(&self) -> bool {
        self.as_connected().is_some_and(|connected| {
            connected.auth_state.is_ok() && connected.connection.supports_logout()
        })
    }

    pub(crate) fn agent_auth_status(
        &self,
    ) -> Option<watch::Receiver<Option<acp_v2::AuthStatusResponse>>> {
        self.as_connected()?.connection.auth_status()
    }

    pub fn active_thread(&self) -> Option<&Entity<ThreadView>> {
        match &self.server_state {
            ServerState::Connected(connected) => connected.active_view(),
            _ => None,
        }
    }

    pub(crate) fn has_saved_input(&self) -> bool {
        self.recovery.is_some() || !self.saved_submissions.is_empty()
    }

    pub fn pending_tool_call<'a>(
        &'a self,
        cx: &'a App,
    ) -> Option<(acp_v2::SessionId, acp_v2::ToolCallId, &'a PermissionOptions)> {
        let session_id = self.active_thread()?.read(cx).session_id.clone();
        self.as_connected()?
            .conversation
            .read(cx)
            .pending_tool_call(&session_id, cx)
    }

    pub fn root_thread_is_waiting_for_input(&self, cx: &App) -> bool {
        let Some(root_thread) = self.root_thread_view() else {
            return false;
        };
        let root_session_id = root_thread.read(cx).thread.read(cx).session_id().clone();
        self.as_connected().is_some_and(|connected| {
            let conversation = connected.conversation.read(cx);
            conversation
                .pending_tool_call(&root_session_id, cx)
                .is_some()
                || !conversation.elicitation_requests.is_empty()
        })
    }

    pub(crate) fn root_thread(&self, cx: &App) -> Option<Entity<AcpThread>> {
        self.root_thread_view()
            .map(|view| view.read(cx).thread.clone())
    }

    pub fn root_thread_view(&self) -> Option<Entity<ThreadView>> {
        self.root_session_id
            .as_ref()
            .and_then(|id| self.thread_view(id))
    }

    pub fn thread_view(&self, session_id: &acp_v2::SessionId) -> Option<Entity<ThreadView>> {
        let connected = self.as_connected()?;
        connected.threads.get(session_id).cloned()
    }

    pub fn as_connected(&self) -> Option<&ConnectedServerState> {
        match &self.server_state {
            ServerState::Connected(connected) => Some(connected),
            _ => None,
        }
    }

    pub fn as_connected_mut(&mut self) -> Option<&mut ConnectedServerState> {
        match &mut self.server_state {
            ServerState::Connected(connected) => Some(connected),
            _ => None,
        }
    }

    pub fn updated_at(&self, cx: &App) -> Option<Instant> {
        self.as_connected()
            .and_then(|connected| connected.conversation.read(cx).updated_at)
    }

    pub fn navigate_to_thread(
        &mut self,
        session_id: acp_v2::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(connected) = self.as_connected_mut() else {
            return;
        };

        connected.navigate_to_thread(session_id);
        if let Some(view) = self.active_thread() {
            view.read(cx).activation_focus_handle(cx).focus(window, cx);
        }
        cx.emit(AcpServerViewEvent::ActiveThreadChanged);
        cx.notify();
    }

    pub fn set_work_dirs(&mut self, work_dirs: PathList, cx: &mut Context<Self>) {
        if let Some(connected) = self.as_connected() {
            connected.conversation.update(cx, |conversation, cx| {
                conversation.set_work_dirs(work_dirs.clone(), cx);
            });
        }
    }
}

enum ServerState {
    Loading {
        _loading: Entity<LoadingView>,
        connection: Option<Rc<dyn AgentConnection>>,
        _request_elicitation_subscription: Option<Subscription>,
    },
    LoadError {
        error: LoadError,
    },
    Connected(ConnectedServerState),
}

// current -> Entity
// hashmap of threads, current becomes session_id
pub struct ConnectedServerState {
    auth_state: AuthState,
    deferred_start: Option<DeferredSessionStart>,
    active_id: Option<acp_v2::SessionId>,
    pub(crate) threads: HashMap<acp_v2::SessionId, Entity<ThreadView>>,
    connection: Rc<dyn AgentConnection>,
    conversation: Entity<Conversation>,
    _connection_entry_subscription: Option<Subscription>,
    _request_elicitation_subscription: Option<Subscription>,
}

enum AuthState {
    Ok,
    Unauthenticated {
        description: Option<Entity<Markdown>>,
        pending_auth_method: Option<acp_v2::AuthMethodId>,
    },
}

impl AuthState {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }
}

struct LoadingView {
    _load_task: Task<()>,
}

/// Keep the original startup task (including its working directories and initial input)
/// alive while the sign-in callout occupies the panel.
struct DeferredSessionStart {
    loading: Entity<LoadingView>,
    signed_in: Option<futures::channel::oneshot::Sender<()>>,
}

#[derive(Debug)]
struct SessionCloseErrors {
    failures: Vec<(acp_v2::SessionId, anyhow::Error)>,
}

impl std::fmt::Display for SessionCloseErrors {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Failed to close agent sessions")?;
        for (session_id, error) in &self.failures {
            write!(formatter, "\n{session_id}: {error:#}")?;
        }
        Ok(())
    }
}

impl std::error::Error for SessionCloseErrors {}

impl ConnectedServerState {
    pub fn active_view(&self) -> Option<&Entity<ThreadView>> {
        self.active_id.as_ref().and_then(|id| self.threads.get(id))
    }

    pub fn has_thread_error(&self, cx: &App) -> bool {
        self.active_view()
            .map_or(false, |view| view.read(cx).thread_error.is_some())
    }

    pub fn navigate_to_thread(&mut self, session_id: acp_v2::SessionId) {
        if self.threads.contains_key(&session_id) {
            self.active_id = Some(session_id);
        }
    }

    pub fn close_all_sessions(&self, cx: &mut App) -> Task<Result<()>> {
        if !self.connection.supports_close_session() {
            return Task::ready(Ok(()));
        }
        // Initiate cleanup before a replacement can rebind the same session IDs.
        let tasks = self
            .threads
            .values()
            .map(|view| {
                let session_id = view.read(cx).thread.read(cx).session_id().clone();
                let closing = self.connection.clone().close_session(&session_id, cx);
                async move { (session_id, closing.await) }
            })
            .collect::<Vec<_>>();
        cx.background_spawn(async move {
            let failures = futures::future::join_all(tasks)
                .await
                .into_iter()
                .filter_map(|(session_id, result)| result.err().map(|error| (session_id, error)))
                .collect::<Vec<_>>();
            if failures.is_empty() {
                Ok(())
            } else {
                Err(SessionCloseErrors { failures }.into())
            }
        })
    }

    fn release_sessions(&self, cx: &mut App) -> Task<Result<()>> {
        if self.connection.should_close_sessions_on_release() {
            self.close_all_sessions(cx)
        } else {
            Task::ready(Ok(()))
        }
    }
}

impl ConversationView {
    pub fn new(
        agent: Rc<dyn AgentServer>,
        connection_store: Entity<AgentConnectionStore>,
        connection_key: Agent,
        existing_session: Option<ExistingSession>,
        thread_id: Option<ThreadId>,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        initial_content: Option<AgentInitialContent>,
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        thread_store: Option<Entity<ThreadStore>>,
        source: AgentThreadSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let agent_server_store = project.read(cx).agent_server_store().clone();
        let code_span_resolver = AgentCodeSpanResolver::new(&project.downgrade(), cx);
        let mut subscriptions = vec![
            cx.observe_global_in::<SettingsStore>(window, Self::agent_ui_font_size_changed),
            cx.observe_global_in::<SettingsStore>(window, Self::invalidate_mermaid_caches),
            cx.observe_global_in::<AgentUiFontSize>(window, Self::agent_ui_font_size_changed),
            cx.observe_global_in::<AgentBufferFontSize>(window, Self::agent_ui_font_size_changed),
            cx.subscribe_in(
                &agent_server_store,
                window,
                Self::handle_agent_servers_updated,
            ),
        ];
        subscriptions.push(cx.subscribe(&project, {
            let resolver = code_span_resolver.clone();
            move |_this: &mut Self, _project, event: &project::Event, cx| {
                if matches!(
                    event,
                    project::Event::WorktreeAdded(_)
                        | project::Event::WorktreeRemoved(_)
                        | project::Event::WorktreeUpdatedEntries(_, _)
                ) {
                    resolver.clear_cache();
                    cx.notify();
                }
            }
        }));

        cx.on_release(|this, cx| {
            this.request_elicitation_form_states.clear();
            this.request_elicitation_focus_states.clear();
            if let Some(connected) = this.as_connected() {
                connected.release_sessions(cx).detach_and_log_err(cx);
            }
            if let Some(tag) = this.notification_tag.take() {
                super::system_notifications::dismiss(cx, &tag);
            }
        })
        .detach();

        let thread_id = thread_id.unwrap_or_else(ThreadId::new);

        Self {
            agent: agent.clone(),
            connection_store: connection_store.clone(),
            connection_key: connection_key.clone(),
            agent_server_store,
            workspace,
            project: project.clone(),
            thread_store,
            thread_id,
            root_session_id: existing_session.as_ref().map(|session| match session {
                ExistingSession::ById(id) => id.clone(),
                ExistingSession::Active(thread) => thread.read(cx).session_id().clone(),
            }),
            server_state: Self::initial_state(
                agent,
                connection_store,
                connection_key,
                existing_session,
                work_dirs,
                title,
                project,
                initial_content,
                source,
                true,
                window,
                cx,
            ),
            recovery: None,
            saved_submissions: Vec::new(),
            pending_selections: Vec::new(),
            notification_tag: None,
            notification_for_action: false,
            notification_subscriptions: Vec::new(),
            auth_task: None,
            loading_status: None,
            last_theme_id: Some(cx.theme().id.clone()),
            draft_prompt_persist_task: None,
            code_span_resolver,
            request_elicitation_form_states: HashMap::default(),
            request_elicitation_focus_states: HashMap::default(),
            _subscriptions: subscriptions,
            focus_handle: cx.focus_handle(),
        }
    }

    fn set_server_state(&mut self, state: ServerState, cx: &mut Context<Self>) {
        if matches!(&state, ServerState::LoadError { .. })
            && let Some(view) = self.root_thread_view()
            && let Some(recovery) = view.read(cx).snapshot_recovery(cx)
        {
            self.draft_prompt_persist_task.take();
            self.recovery = Some(recovery);
        }
        let previous_request_elicitation_connection = self.request_elicitation_connection();
        let next_request_elicitation_connection =
            Self::request_elicitation_connection_for_state(&state);

        if let Some(connected) = self.as_connected() {
            connected.release_sessions(cx).detach_and_log_err(cx);
        }

        if let Some(connection) = previous_request_elicitation_connection
            && !next_request_elicitation_connection
                .as_ref()
                .is_some_and(|next_connection| Rc::ptr_eq(&connection, next_connection))
        {
            self.request_elicitation_form_states.clear();
            self.request_elicitation_focus_states.clear();
        }

        self.server_state = state;
        cx.emit(StateChange);
        cx.emit(AcpServerViewEvent::ActiveThreadChanged);
        if matches!(&self.server_state, ServerState::Connected(_)) {
            cx.emit(RootThreadUpdated);
        }
        cx.notify();
    }

    fn request_elicitation_subscription(
        connection: &Rc<dyn AgentConnection>,
        cx: &mut Context<Self>,
    ) -> Option<Subscription> {
        let store = connection.request_elicitations()?;
        Some(cx.observe(&store, |this, _store, cx| {
            if let Some(active_thread) = this.active_thread().cloned() {
                active_thread.update(cx, |_thread, cx| cx.notify());
            }
            cx.notify();
        }))
    }

    fn request_elicitation_connection(&self) -> Option<Rc<dyn AgentConnection>> {
        Self::request_elicitation_connection_for_state(&self.server_state)
    }

    fn active_thread_renders_request_elicitations(&self) -> bool {
        match &self.server_state {
            ServerState::Connected(connected) => {
                connected.auth_state.is_ok() && connected.active_view().is_some()
            }
            _ => false,
        }
    }

    fn request_elicitation_connection_for_state(
        state: &ServerState,
    ) -> Option<Rc<dyn AgentConnection>> {
        match state {
            ServerState::Loading {
                connection: Some(connection),
                ..
            } => Some(connection.clone()),
            ServerState::Connected(connected) => Some(connected.connection.clone()),
            ServerState::Loading {
                connection: None, ..
            }
            | ServerState::LoadError { .. } => None,
        }
    }

    fn request_elicitation_store(&self) -> Option<Entity<ElicitationStore>> {
        self.request_elicitation_connection()?
            .request_elicitations()
    }

    /// Drops the cached connection for this agent (so the next request spawns a
    /// fresh server process) and rebuilds the thread state from scratch.
    pub(crate) fn retry_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connection_store.update(cx, |store, cx| {
            store.restart_connection(self.connection_key.clone(), self.agent.clone(), cx);
        });
        self.reset(window, cx);
    }

    /// Restarting the agent would leave an active session running in the old process, out of
    /// the user's reach.
    fn retry_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entry = self.connection_store.read(cx).entry(&self.connection_key);
        if let Some(entry) = entry
            && let AgentConnectionEntry::Connected(state) = entry.read(cx)
            && let Some(session_id) = &self.root_session_id
            && state.connection.is_session_interrupted(session_id)
        {
            self.reset(window, cx);
        } else {
            self.retry_connection(window, cx);
        }
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (resume_session_id, work_dirs, title) = self
            .root_thread_view()
            .map(|thread_view| {
                let tv = thread_view.read(cx);
                let thread = tv.thread.read(cx);
                (
                    Some(thread.session_id().clone()),
                    thread.work_dirs().cloned(),
                    thread.title(),
                )
            })
            .or_else(|| {
                self.recovery.as_ref().map(|recovery| {
                    (
                        Some(recovery.session_id.clone()),
                        recovery.work_dirs.clone(),
                        recovery.title.clone(),
                    )
                })
            })
            .unwrap_or_else(|| {
                let session_id = self.root_session_id.clone();
                let (work_dirs, title) = session_id
                    .as_ref()
                    .and_then(|id| {
                        let store = ThreadMetadataStore::try_global(cx)?;
                        let entry = store.read(cx).entry_by_session(id)?;
                        Some((Some(entry.folder_paths().clone()), entry.title()))
                    })
                    .unwrap_or((None, None));
                (session_id, work_dirs, title)
            });

        self.clear_resolved_request_elicitations(cx);
        self.loading_status = None;

        let state = Self::initial_state(
            self.agent.clone(),
            self.connection_store.clone(),
            self.connection_key.clone(),
            resume_session_id.map(ExistingSession::ById),
            work_dirs,
            title,
            self.project.clone(),
            None,
            AgentThreadSource::AgentPanel,
            // Explicit retries, including after a successful login, must reach the agent
            // even if its last reported snapshot still says signed out.
            false,
            window,
            cx,
        );
        self.set_server_state(state, cx);
    }

    fn initial_state(
        agent: Rc<dyn AgentServer>,
        connection_store: Entity<AgentConnectionStore>,
        connection_key: Agent,
        existing_session: Option<ExistingSession>,
        work_dirs: Option<PathList>,
        title: Option<SharedString>,
        project: Entity<Project>,
        initial_content: Option<AgentInitialContent>,
        source: AgentThreadSource,
        preflight_new_session: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ServerState {
        if project.read(cx).is_via_collab()
            && agent.clone().downcast::<NativeAgentServer>().is_none()
        {
            return ServerState::LoadError {
                error: LoadError::Other(
                    "External agents are not yet supported in shared projects.".into(),
                ),
            };
        }
        let work_dirs = work_dirs.unwrap_or_else(|| project.read(cx).default_path_list(cx));

        let (connection_entry, connect_result) =
            if let Some(ExistingSession::Active(thread)) = &existing_session {
                // The store may have replaced the connection while the fork was in flight.
                let connection = thread.read(cx).connection().clone();
                let entry = connection_store
                    .read(cx)
                    .entry(&connection_key)
                    .filter(|entry| {
                        matches!(entry.read(cx), AgentConnectionEntry::Connected(state)
                            if Rc::ptr_eq(&state.connection, &connection))
                    })
                    .cloned();
                (
                    entry,
                    Task::ready(Ok(AgentConnectedState { connection })).shared(),
                )
            } else {
                let entry = connection_store.update(cx, |store, cx| {
                    store.request_connection(connection_key, agent, cx)
                });
                let result = entry.read(cx).wait_for_connection();
                (Some(entry), result)
            };

        let connection_entry_subscription = connection_entry.map(|connection_entry| {
            cx.subscribe(&connection_entry, |this, _entry, event, cx| match event {
                AgentConnectionEntryEvent::NewVersionAvailable(version) => {
                    if let Some(thread) = this.root_thread_view() {
                        thread.update(cx, |thread, cx| {
                            thread.new_server_version_available = Some(version.clone());
                            cx.notify();
                        });
                    }
                }
                AgentConnectionEntryEvent::LoadingStatusChanged(status) => {
                    this.loading_status = status.clone();
                    cx.notify();
                }
            })
        });

        let side = crate::agent_sidebar_side(cx);
        let thread_location = "current_worktree";

        let load_task = cx.spawn_in(window, async move |this, cx| {
            let connection = match connect_result.await {
                Ok(AgentConnectedState { connection, .. }) => connection,
                Err(err) => {
                    this.update_in(cx, |this, window, cx| {
                        this.handle_load_error(err, window, cx);
                        cx.notify();
                    })
                    .log_err();
                    return;
                }
            };

            this.update_in(cx, |this, _window, cx| {
                let request_elicitation_subscription =
                    Self::request_elicitation_subscription(&connection, cx);
                if let ServerState::Loading {
                    connection: loading_connection,
                    _request_elicitation_subscription,
                    ..
                } = &mut this.server_state
                {
                    *loading_connection = Some(connection.clone());
                    *_request_elicitation_subscription = request_elicitation_subscription;
                    cx.notify();
                }
            })
            .log_err();

            telemetry::event!(
                "Agent Thread Started",
                agent = connection.telemetry_id(),
                source = source.as_str(),
                side = side,
                thread_location = thread_location
            );

            if preflight_new_session
                && existing_session.is_none()
                && Self::preflight_auth(&this, &connection, cx).await.is_err()
            {
                // The view or its pending startup was replaced.
                return;
            }

            let mut history_unavailable = false;
            let Some(task) = this
                .update_in(cx, |this, _window, cx| {
                    let connection = connection.clone();
                    match existing_session {
                        None => connection.new_session(project, work_dirs, cx),
                        Some(ExistingSession::Active(thread)) => {
                            history_unavailable = true;
                            Task::ready(Ok(thread))
                        }
                        Some(ExistingSession::ById(id)) if connection.supports_load_session() => {
                            connection.load_session(id, project, work_dirs, title, cx)
                        }
                        Some(ExistingSession::ById(_)) if this.recovery.is_some() => {
                            Task::ready(Err(anyhow!(
                                "Reconnecting requires full history replay. Saved input has been kept."
                            )))
                        }
                        Some(ExistingSession::ById(id)) => {
                            history_unavailable = true;
                            connection.resume_session(id, project, work_dirs, title, cx)
                        }
                    }
                })
                .log_err()
            else {
                return;
            };

            let result = task.await;
            if let Err(error) = &result
                && let Some(auth_required) = AuthRequired::from_error(error)
            {
                cx.update(|window, cx| {
                    Self::handle_auth_required(this, auth_required, connection, None, window, cx)
                })
                .log_err();
                return;
            }

            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(thread) => {
                        if let Some(recovery) = &this.recovery {
                            thread.update(cx, |thread, cx| {
                                thread.set_draft_prompt(Some(recovery.draft.clone()), cx);
                            });
                        }
                        this.clear_resolved_request_elicitations_for_connection(&connection, cx);
                        let root_session_id = thread.read(cx).session_id().clone();

                        let conversation = cx.new(|cx| {
                            let mut conversation = Conversation::default();
                            conversation.register_thread(thread.clone(), cx);
                            conversation
                        });

                        let current = this.new_thread_view(
                            thread,
                            conversation.clone(),
                            history_unavailable,
                            initial_content,
                            window,
                            cx,
                        );

                        if let Some(recovery) = &this.recovery {
                            current.update(cx, |view, cx| {
                                view.restore_recovery(recovery, window, cx);
                            });
                        }

                        if this.has_pending_selections() {
                            current.update(cx, |thread, cx| {
                                thread.message_editor.update(cx, |editor, cx| {
                                    for selection in std::mem::take(&mut this.pending_selections) {
                                        editor.insert_selections(selection, window, cx);
                                    }
                                });
                            });
                        }

                        if this.focus_handle.contains_focused(window, cx) {
                            current
                                .read(cx)
                                .message_editor
                                .focus_handle(cx)
                                .focus(window, cx);
                        }

                        this.root_session_id = Some(root_session_id.clone());
                        let request_elicitation_subscription =
                            Self::request_elicitation_subscription(&connection, cx);
                        this.set_server_state(
                            ServerState::Connected(ConnectedServerState {
                                connection,
                                auth_state: AuthState::Ok,
                                deferred_start: None,
                                active_id: Some(root_session_id.clone()),
                                threads: HashMap::from_iter([(root_session_id, current)]),
                                conversation,
                                _connection_entry_subscription: connection_entry_subscription,
                                _request_elicitation_subscription: request_elicitation_subscription,
                            }),
                            cx,
                        );
                        if let Some(recovery) = this.recovery.take() {
                            this.saved_submissions.extend(recovery.submissions);
                        }
                    }
                    Err(err) => {
                        this.handle_load_error(
                            LoadError::Other(err.to_string().into()),
                            window,
                            cx,
                        );
                    }
                };
            })
            .log_err();
        });

        let loading_view = cx.new(|_cx| LoadingView {
            _load_task: load_task,
        });

        ServerState::Loading {
            _loading: loading_view,
            connection: None,
            _request_elicitation_subscription: None,
        }
    }

    async fn preflight_auth(
        this: &WeakEntity<Self>,
        connection: &Rc<dyn AgentConnection>,
        cx: &mut gpui::AsyncWindowContext,
    ) -> Result<()> {
        use gpui::FutureExt as _;

        let Some(mut status) = connection.auth_status() else {
            return Ok(());
        };
        if !connection
            .auth_methods()
            .iter()
            .any(acp_thread::auth_methods::is_supported)
        {
            return Ok(());
        }
        // The query is shared by all views. A slow agent must not hold up session/new.
        if status.borrow().is_none()
            && !matches!(
                status
                    .changed()
                    .with_timeout(Duration::from_millis(200), cx.background_executor())
                    .await,
                Ok(Ok(()))
            )
        {
            return Ok(());
        }
        if !status
            .borrow()
            .as_ref()
            .is_some_and(|s| s.state == acp_v2::AuthState::Unauthenticated)
        {
            return Ok(());
        }

        let (signed_in, wait) = futures::channel::oneshot::channel();
        cx.update(|window, cx| {
            Self::handle_auth_required(
                this.clone(),
                AuthRequired::new(),
                connection.clone(),
                Some(signed_in),
                window,
                cx,
            )
        })?;
        let mut wait = wait.fuse();
        loop {
            futures::select_biased! {
                result = wait => { result?; break; },
                update = status.recv().fuse() => {
                    if !update?.is_some_and(|snapshot| snapshot.state == acp_v2::AuthState::Unauthenticated)
                        && this.read_with(cx, |view, _| view.auth_task.is_none())? {
                        break;
                    }
                }
            }
        }

        this.update(cx, |view, cx| -> Result<()> {
            let deferred = view
                .as_connected_mut()
                .and_then(|s| s.deferred_start.take())
                .context("Session startup was replaced")?;
            let subscription = Self::request_elicitation_subscription(connection, cx);
            view.set_server_state(
                ServerState::Loading {
                    _loading: deferred.loading,
                    connection: Some(connection.clone()),
                    _request_elicitation_subscription: subscription,
                },
                cx,
            );
            Ok(())
        })?
    }

    fn new_thread_view(
        &self,
        thread: Entity<AcpThread>,
        conversation: Entity<Conversation>,
        history_unavailable: bool,
        initial_content: Option<AgentInitialContent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ThreadView> {
        let agent_id = self.agent.agent_id();
        let connection = thread.read(cx).connection().clone();
        let session_id = thread.read(cx).session_id().clone();
        let available_skills = connection
            .clone()
            .downcast::<agent::NativeAgentConnection>()
            .map(|native_connection| native_available_skills(&native_connection, &session_id, cx))
            .unwrap_or_default();
        let session_capabilities = Arc::new(RwLock::new(SessionCapabilities::new(
            connection.description_format(),
            thread.read(cx).prompt_capabilities().clone(),
            thread.read(cx).available_commands().to_vec(),
            available_skills,
        )));

        let action_log = thread.read(cx).action_log().clone();

        let entry_view_state = cx.new(|_| {
            EntryViewState::new(
                self.workspace.clone(),
                self.project.downgrade(),
                self.thread_store.clone(),
                session_capabilities.clone(),
                self.agent.agent_id(),
            )
        });

        let count = thread.read(cx).entries().len();
        let list_state = ListState::new(0, gpui::ListAlignment::Top, px(2048.0));
        list_state.set_follow_mode(gpui::FollowMode::Tail);
        list_state.set_item_measurement_readiness({
            let thread = thread.downgrade();
            move |index, cx| {
                thread.upgrade().is_none_or(|thread| {
                    thread
                        .read(cx)
                        .entries()
                        .get(index)
                        .is_none_or(|entry| !entry.has_pending_markdown_render(cx))
                })
            }
        });

        entry_view_state.update(cx, |view_state, cx| {
            for ix in 0..count {
                view_state.sync_entry_initial(ix, &thread, window, cx);
            }
            list_state.splice_focusable(
                0..0,
                (0..count).map(|ix| view_state.entry(ix)?.focus_handle(cx)),
            );
        });

        let restored_scroll_position = thread
            .read(cx)
            .ui_scroll_position()
            .filter(|offset| offset.item_ix < count);
        if let Some(scroll_position) = restored_scroll_position {
            list_state.scroll_to(scroll_position);
        } else {
            list_state.scroll_to_end();
        }

        // A subagent's edits are also recorded in its parent's action log, so reviewing the
        // root thread covers the whole conversation.
        if thread.read(cx).parent_session_id().is_none() {
            AgentDiff::set_active_thread(&self.workspace, thread.clone(), window, cx);
        }

        let connection = thread.read(cx).connection().clone();
        let session_id = thread.read(cx).session_id().clone();

        // Check for config options first
        // Config options take precedence over legacy mode/model selectors
        let config_options_provider = connection.session_config_options(&session_id, cx);

        let config_options_view;
        let mode_selector;
        let model_selector;
        if let Some(config_options) = config_options_provider {
            // Use config options - don't create mode_selector or model_selector
            let agent_server = self.agent.clone();
            let fs = self.project.read(cx).fs().clone();
            config_options_view =
                Some(cx.new(|cx| {
                    ConfigOptionsView::new(config_options, agent_server, fs, window, cx)
                }));
            model_selector = None;
            mode_selector = None;
        } else {
            // Fall back to dedicated mode/model selectors
            config_options_view = None;
            model_selector = connection.model_selector(&session_id).map(|selector| {
                cx.new(|cx| {
                    ModelSelectorPopover::new(
                        selector,
                        PopoverMenuHandle::default(),
                        self.focus_handle(cx),
                        window,
                        cx,
                    )
                })
            });

            mode_selector = connection
                .session_modes(&session_id, cx)
                .map(|session_modes| {
                    let fs = self.project.read(cx).fs().clone();
                    cx.new(|_cx| ModeSelector::new(session_modes, self.agent.clone(), fs))
                });
        }

        let subscriptions = vec![
            cx.subscribe_in(&thread, window, Self::handle_thread_event),
            cx.observe(&action_log, |_, _, cx| cx.notify()),
        ];

        // Deferred because this view is only added to `threads` after it is built.
        if thread.read(cx).subagents().next().is_some()
            || subagent_sessions_referenced_by_tool_calls(thread.read(cx))
                .next()
                .is_some()
        {
            let parent_session_id = thread.read(cx).session_id().clone();
            cx.spawn_in(window, async move |this, cx| {
                this.update_in(cx, |this, window, cx| {
                    this.add_subagent_thread_views(&parent_session_id, window, cx);
                })
            })
            .detach();
        }

        let profile_selector: Option<Rc<agent::NativeAgentConnection>> =
            connection.clone().downcast();
        let profile_selector = profile_selector
            .and_then(|native_connection| native_connection.thread(&session_id, cx))
            .map(|native_thread| {
                cx.new(|cx| {
                    ProfileSelector::new(Arc::new(native_thread), self.focus_handle(cx), cx)
                })
            });

        let agent_display_name = self.agent_display_name(connection.as_ref(), cx);

        let agent_icon = self.agent.logo();
        let agent_icon_from_external_svg = self
            .agent_server_store
            .read(cx)
            .agent_icon(&self.agent.agent_id())
            .or_else(|| {
                project::AgentRegistryStore::try_global(cx).and_then(|store| {
                    store
                        .read(cx)
                        .agent(&self.agent.agent_id())
                        .and_then(|a| a.icon_path().cloned())
                })
            });

        let weak = cx.weak_entity();
        cx.new(|cx| {
            ThreadView::new(
                self.thread_id,
                thread,
                conversation,
                weak,
                agent_icon,
                agent_icon_from_external_svg,
                agent_id,
                agent_display_name,
                self.workspace.clone(),
                entry_view_state,
                config_options_view,
                mode_selector,
                model_selector,
                profile_selector,
                list_state,
                session_capabilities,
                history_unavailable,
                self.project.downgrade(),
                self.code_span_resolver.clone(),
                self.thread_store.clone(),
                initial_content,
                subscriptions,
                window,
                cx,
            )
        })
    }

    fn handle_auth_required(
        this: WeakEntity<Self>,
        err: AuthRequired,
        connection: Rc<dyn AgentConnection>,
        resume_start: Option<futures::channel::oneshot::Sender<()>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        this.update(cx, |this, cx| {
            let description = err
                .description
                .map(|desc| agent_error_markdown(desc.into(), connection.protocol_version(), cx));
            let auth_state = AuthState::Unauthenticated {
                pending_auth_method: None,
                description,
            };
            if let Some(connected) = this.as_connected_mut() {
                connected.auth_state = auth_state;
                if let Some(view) = connected.active_view() {
                    view.update(cx, |view, cx| {
                        view.message_queue.pause();
                        cx.notify();
                    });
                }
                cx.emit(StateChange);
                if let Some(view) = connected.active_view()
                    && view
                        .read(cx)
                        .message_editor
                        .focus_handle(cx)
                        .is_focused(window)
                {
                    this.focus_handle.focus(window, cx)
                }
            } else {
                let request_elicitation_subscription =
                    Self::request_elicitation_subscription(&connection, cx);
                let deferred_start = match (&this.server_state, resume_start) {
                    (ServerState::Loading { _loading, .. }, Some(signed_in)) => {
                        Some(DeferredSessionStart {
                            loading: _loading.clone(),
                            signed_in: Some(signed_in),
                        })
                    }
                    _ => None,
                };
                this.set_server_state(
                    ServerState::Connected(ConnectedServerState {
                        auth_state,
                        deferred_start,
                        active_id: None,
                        threads: HashMap::default(),
                        connection,
                        conversation: cx.new(|_cx| Conversation::default()),
                        _connection_entry_subscription: None,
                        _request_elicitation_subscription: request_elicitation_subscription,
                    }),
                    cx,
                );
            }
            cx.notify();
        })
        .ok();
    }

    fn handle_load_error(&mut self, err: LoadError, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(view) = self.root_thread_view() {
            if view
                .read(cx)
                .message_editor
                .focus_handle(cx)
                .is_focused(window)
            {
                self.focus_handle.focus(window, cx)
            }
        }
        self.emit_load_error_telemetry(&err);
        self.set_server_state(ServerState::LoadError { error: err }, cx);
    }

    fn handle_agent_servers_updated(
        &mut self,
        _agent_server_store: &Entity<project::AgentServerStore>,
        _event: &project::AgentServersUpdated,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Reattachment after observation loss must not reuse the cached, closed connection.
        if self.recovery.is_some() {
            return;
        }
        // If we're in a LoadError state OR have a thread_error set (which can happen
        // when agent.connect() fails during loading), retry loading the thread.
        // This handles the case where a thread is restored before authentication completes.
        let should_retry = match &self.server_state {
            ServerState::Loading { .. } => false,
            ServerState::LoadError { .. } => true,
            ServerState::Connected(connected) => {
                connected.auth_state.is_ok() && connected.has_thread_error(cx)
            }
        };

        if should_retry {
            if let Some(active) = self.root_thread_view() {
                active.update(cx, |active, cx| {
                    active.clear_thread_error(cx);
                });
            }
            self.reset(window, cx);
        }
    }

    pub fn agent_key(&self) -> &Agent {
        &self.connection_key
    }

    /// User renames are stored in ThreadMetadataStore.
    /// Some agents can't set titles directly, so this should be checked
    /// when rendering the thread's title.
    fn title_override(&self, cx: &App) -> Option<SharedString> {
        ThreadMetadataStore::try_global(cx).and_then(|store| {
            store
                .read(cx)
                .entry(self.thread_id)
                .and_then(|metadata| metadata.title_override.clone())
        })
    }

    pub fn title(&self, cx: &App) -> SharedString {
        match &self.server_state {
            ServerState::Connected(view) => view
                .active_view()
                .and_then(|v| v.read(cx).thread.read(cx).title())
                .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into()),
            ServerState::Loading { .. } => self
                .loading_status
                .clone()
                .unwrap_or_else(|| "Loading…".into()),
            ServerState::LoadError { error, .. } => match error {
                LoadError::Unsupported { .. } => {
                    format!("Upgrade {}", self.agent.agent_id()).into()
                }
                LoadError::FailedToInstall(_) => {
                    format!("Failed to Install {}", self.agent.agent_id()).into()
                }
                LoadError::Exited { .. } => format!("{} Exited", self.agent.agent_id()).into(),
                LoadError::Other(_) => format!("Error Loading {}", self.agent.agent_id()).into(),
            },
        }
    }

    pub fn cancel_generation(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = self.active_thread() {
            active.update(cx, |active, cx| {
                active.cancel_generation(cx);
            });
        }
    }

    pub fn parent_id(&self) -> ThreadId {
        self.thread_id
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.server_state, ServerState::Loading { .. })
    }

    fn send_queued_after_confirmed_idle(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.root_thread_view().is_some_and(|active| {
            active.update(cx, |active, cx| {
                let is_first_editor_focused = active
                    .message_queue
                    .first()
                    .is_some_and(|entry| entry.editor.focus_handle(cx).is_focused(window));
                active.send_queued_message_after_generation_stopped(
                    is_first_editor_focused,
                    window,
                    cx,
                )
            })
        })
    }

    fn handle_thread_event(
        &mut self,
        thread: &Entity<AcpThread>,
        event: &AcpThreadEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session_id = thread.read(cx).session_id().clone();
        let is_current_owner = self.as_connected().is_some_and(|connected| {
            connected
                .threads
                .get(&session_id)
                .is_some_and(|view| view.read(cx).thread == *thread)
        });
        if !is_current_owner {
            return;
        };
        let is_subagent = thread.read(cx).parent_session_id().is_some();
        if !is_subagent && affects_thread_metadata(event) {
            cx.emit(RootThreadUpdated);
        }
        match event {
            AcpThreadEvent::ActivityConfirmedIdle => {
                if !is_subagent {
                    self.send_queued_after_confirmed_idle(window, cx);
                }
            }
            AcpThreadEvent::StatusChanged => {
                if let Some(active) = self.thread_view(&session_id) {
                    active.update(cx, |active, cx| {
                        active.sync_reported_activity(cx);
                        active.sync_generating_indicator(cx);
                    });
                }
                self.dismiss_notification_if_resumed(false, cx);
            }
            AcpThreadEvent::SubmissionUpdated(submission_id) => {
                if let Some(active) = self.thread_view(&session_id) {
                    let is_latest = thread.read(cx).latest_submission_id() == Some(*submission_id);
                    active.update(cx, |active, cx| {
                        if is_latest {
                            active.current_submission = Some(*submission_id);
                        }
                        active.sync_submission_reveal(*submission_id, cx);
                        cx.notify();
                    });
                }
            }
            AcpThreadEvent::NewEntry => {
                let len = thread.read(cx).entries().len();
                let index = len - 1;
                if let Some(active) = self.thread_view(&session_id) {
                    let entry_view_state = active.read(cx).entry_view_state.clone();
                    let list_state = active.read(cx).list_state.clone();
                    entry_view_state.update(cx, |view_state, cx| {
                        view_state.sync_entry(index, thread, window, cx);
                        list_state.splice_focusable(
                            index..index,
                            [view_state
                                .entry(index)
                                .and_then(|entry| entry.focus_handle(cx))],
                        );
                    });
                    let auto_focus_if_eligible =
                        !self.is_any_request_elicitation_focused(window, cx);
                    active.update(cx, |active, cx| {
                        active.sync_elicitation_state_for_entry(
                            index,
                            auto_focus_if_eligible,
                            window,
                            cx,
                        );
                        active.sync_editor_mode(cx);
                        active.sync_generating_indicator(cx);
                    });
                }
            }
            AcpThreadEvent::EntryUpdated(index) => {
                if let Some(active) = self.thread_view(&session_id) {
                    let entry_view_state = active.read(cx).entry_view_state.clone();
                    let list_state = active.read(cx).list_state.clone();
                    entry_view_state.update(cx, |view_state, cx| {
                        view_state.sync_entry(*index, thread, window, cx);
                    });
                    list_state.remeasure_items(*index..*index + 1);
                    active.update(cx, |active, cx| {
                        if active.editing_message == Some(*index)
                            && thread.read(cx).edit_target(*index, cx).is_none()
                        {
                            active.editing_message = None;
                            cx.notify();
                        }
                        active.sync_elicitation_state_for_entry(*index, false, window, cx);
                        active.auto_expand_streaming_thought(cx);
                        active.sync_generating_indicator(cx);
                    });
                }
            }
            AcpThreadEvent::EntriesRemoved(range) => {
                if let Some(active) = self.thread_view(&session_id) {
                    let entry_view_state = active.read(cx).entry_view_state.clone();
                    let list_state = active.read(cx).list_state.clone();
                    entry_view_state.update(cx, |view_state, _cx| view_state.remove(range.clone()));
                    list_state.splice(range.clone(), 0);
                    active.update(cx, |active, cx| {
                        active.editing_message = active
                            .editing_message
                            .filter(|index| !range.contains(index));
                        active.sync_editor_mode(cx);
                        cx.notify();
                    });
                }
            }
            AcpThreadEvent::SubagentSpawned(subagent_session_id) => {
                if let Some(subagent) = thread.read(cx).subagent(subagent_session_id).cloned() {
                    self.add_subagent_thread_view(subagent, window, cx);
                }
            }
            // The parent's card and permission rows read the association; the notify below
            // redraws them.
            AcpThreadEvent::SubagentAssociationUpdated => {}
            AcpThreadEvent::ToolAuthorizationRequested(_) => {
                self.notify_for_action("Waiting for tool confirmation", window, cx);
            }
            AcpThreadEvent::ToolAuthorizationReceived(_) => {
                self.dismiss_notification_if_resumed(true, cx);
            }
            AcpThreadEvent::ElicitationRequested(_) => {
                self.notify_for_action("Waiting for input", window, cx);
            }
            AcpThreadEvent::ElicitationResponded(_) => {
                self.dismiss_notification_if_resumed(true, cx);
            }
            AcpThreadEvent::Retry(retry) => {
                if let Some(active) = self.thread_view(&session_id) {
                    active.update(cx, |active, _cx| {
                        active.thread_retry_status = Some(retry.clone());
                    });
                }
            }
            AcpThreadEvent::Stopped {
                activity_generation,
                activity_duration,
                stop_reason,
            } => {
                if thread.read(cx).uses_reported_activity()
                    && let Some(active) = self.thread_view(&session_id)
                {
                    active
                        .read(cx)
                        .report_activity_completion(stop_reason, *activity_duration, cx);
                }
                if thread.read(cx).activity_generation() != *activity_generation
                    || thread.read(cx).foreground_activity() != ForegroundActivity::Idle
                {
                    return;
                }
                if !is_subagent {
                    self.dismiss_notification_if_resumed(true, cx);
                }
                if let Some(active) = self.thread_view(&session_id) {
                    let is_generating =
                        matches!(thread.read(cx).status(), ThreadStatus::Generating);
                    active.update(cx, |active, cx| {
                        if !is_generating {
                            if thread.read(cx).uses_reported_activity() {
                                active.sync_follow_agent_state(cx);
                            }
                            active.thread_retry_status.take();
                            active.clear_auto_expand_tracking(cx);
                            if active.list_state.is_following_tail() {
                                active.list_state.scroll_to_end();
                            }
                        }
                        active.sync_generating_indicator(cx);
                    });
                }
                if is_subagent && *stop_reason == Some(acp_v2::StopReason::EndTurn) {
                    thread.update(cx, |thread, cx| {
                        thread.mark_as_subagent_output(cx);
                    });
                }

                if *stop_reason == Some(acp_v2::StopReason::MaxTokens)
                    && thread.read(cx).uses_reported_activity()
                {
                    if let Some(active) = self.thread_view(&session_id) {
                        active.update(cx, |active, cx| {
                            active.message_queue.pause();
                            active
                                .handle_thread_error(anyhow::Error::new(MaxOutputTokensError), cx);
                        });
                    }
                    if !is_subagent {
                        self.notify_with_sound(
                            "Agent stopped at the output token limit",
                            window,
                            cx,
                        );
                    }
                    return;
                }
                if *stop_reason == Some(acp_v2::StopReason::Refusal)
                    && thread.read(cx).uses_reported_activity()
                {
                    if let Some(active) = self.thread_view(&session_id) {
                        active.update(cx, |active, cx| {
                            active.message_queue.pause();
                            active.handle_thread_error(ThreadError::Refusal, cx);
                        });
                    }
                    if !is_subagent {
                        self.notify_with_sound(
                            "Agent refused to respond to this request",
                            window,
                            cx,
                        );
                    }
                    return;
                }
                if let Some(acp_v2::StopReason::Error(details)) = stop_reason
                    && thread.read(cx).uses_reported_activity()
                {
                    if let Some(active) = self.thread_view(&session_id) {
                        let error = thread
                            .read(cx)
                            .local_execution_error()
                            .map(|error| ThreadError::from(error.as_ref()))
                            .unwrap_or_else(|| {
                                let error = details
                                    .error
                                    .as_deref()
                                    .map(|error| anyhow::Error::new(error.clone()))
                                    .unwrap_or_else(|| {
                                        anyhow!("Agent stopped because of an error")
                                    });
                                ThreadError::from(error)
                            });
                        active.update(cx, |active, cx| {
                            active.message_queue.pause();
                            active.handle_thread_error(error, cx);
                        });
                    }
                    if !is_subagent {
                        self.notify_with_sound("Agent stopped because of an error", window, cx);
                    }
                    return;
                }
                if is_subagent {
                    return;
                }

                let sent_queued_message = self.send_queued_after_confirmed_idle(window, cx);

                // Skip notifying when a queued message was just auto-sent: the agent
                // is not actually idle and a notification here would fire just before the
                // next turn starts.
                if !sent_queued_message {
                    let used_tools = thread.read(cx).used_tools_since_last_user_message();
                    self.notify_with_sound(
                        if used_tools {
                            "Finished running tools"
                        } else {
                            "New message"
                        },
                        window,
                        cx,
                    );
                }
            }
            AcpThreadEvent::Refusal => {
                let error = ThreadError::Refusal;
                if let Some(active) = self.thread_view(&session_id) {
                    active.update(cx, |active, cx| {
                        active.handle_thread_error(error, cx);
                        active.thread_retry_status.take();
                    });
                }
                if !is_subagent {
                    let model_or_agent_name = self.current_model_name(cx);
                    let notification_message =
                        format!("{} refused to respond to this request", model_or_agent_name);
                    self.notify_with_sound(&notification_message, window, cx);
                }
            }
            AcpThreadEvent::Error => {
                if let Some(active) = self.thread_view(&session_id) {
                    let is_generating =
                        matches!(thread.read(cx).status(), ThreadStatus::Generating);
                    active.update(cx, |active, cx| {
                        if !is_generating {
                            active.thread_retry_status.take();
                            if active.list_state.is_following_tail() {
                                active.list_state.scroll_to_end();
                            }
                        }
                        active.sync_generating_indicator(cx);
                    });
                }
                if !is_subagent {
                    self.notify_with_sound("Agent stopped due to an error", window, cx);
                }
            }
            AcpThreadEvent::ConnectionLost => {
                self.handle_load_error(
                    LoadError::Other(
                        "Agent connection lost. Reconnect to restore the conversation.".into(),
                    ),
                    window,
                    cx,
                );
            }
            AcpThreadEvent::LoadError(error) => {
                thread.update(cx, |thread, cx| thread.handle_connection_lost(cx));
                if let Some(view) = self.root_thread_view() {
                    if view
                        .read(cx)
                        .message_editor
                        .focus_handle(cx)
                        .is_focused(window)
                    {
                        self.focus_handle.focus(window, cx)
                    }
                }
                self.set_server_state(
                    ServerState::LoadError {
                        error: error.clone(),
                    },
                    cx,
                );
            }
            AcpThreadEvent::TitleUpdated => {
                let title = self
                    .title_override(cx)
                    .or_else(|| thread.read(cx).title())
                    .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into());
                if let Some(active_thread) = self.thread_view(&session_id) {
                    active_thread.update(cx, |active_thread, cx| {
                        active_thread.sync_title_editor(title, window, cx);
                    });
                }
                cx.notify();
            }
            AcpThreadEvent::PromptCapabilitiesUpdated => {
                if let Some(active) = self.thread_view(&session_id) {
                    active.update(cx, |active, _cx| {
                        active.session_capabilities.write().set_prompt_capabilities(
                            thread.read(_cx).prompt_capabilities().clone(),
                        );
                    });
                }
            }
            AcpThreadEvent::TokenUsageUpdated(update) => {
                if let Some(active) = self.thread_view(&session_id) {
                    active.update(cx, |active, cx| {
                        active.update_turn_tokens(*update, cx);
                    });
                }
            }
            AcpThreadEvent::AvailableCommandsUpdated(available_commands) => {
                if let Some(thread_view) = self.thread_view(&session_id) {
                    let available_skills = thread
                        .read(cx)
                        .connection()
                        .clone()
                        .downcast::<agent::NativeAgentConnection>()
                        .map(|native_connection| {
                            native_available_skills(&native_connection, &session_id, cx)
                        })
                        .unwrap_or_default();

                    let agent_display_name =
                        self.agent_display_name(thread.read(cx).connection().as_ref(), cx);

                    thread_view.update(cx, |thread_view, cx| {
                        let has_slash_completions = {
                            let mut session_capabilities = thread_view.session_capabilities.write();
                            session_capabilities.set_available_commands(available_commands.clone());
                            session_capabilities.set_available_skills(available_skills);
                            session_capabilities.has_slash_completions()
                        };
                        let new_placeholder =
                            placeholder_text(agent_display_name.as_ref(), has_slash_completions);
                        thread_view.message_editor.update(cx, |editor, cx| {
                            editor.set_placeholder_text(&new_placeholder, window, cx);
                        });
                    });
                }
            }
            AcpThreadEvent::ModeUpdated(_mode) => {
                // The connection keeps track of the mode
                cx.notify();
            }
            AcpThreadEvent::ConfigOptionsUpdated(_) => {
                // The watch task in ConfigOptionsView handles rebuilding selectors
                cx.notify();
            }
            AcpThreadEvent::WorkingDirectoriesUpdated => {
                cx.notify();
            }
            AcpThreadEvent::NoticesUpdated => {
                if let Some(thread_view) = self.thread_view(&session_id) {
                    thread_view.update(cx, |_, cx| cx.notify());
                }
            }
            AcpThreadEvent::PromptUpdated => {
                if !is_subagent && thread.read(cx).is_draft_thread() {
                    self.schedule_draft_prompt_persist(cx);
                }
                cx.notify();
            }
        }
        cx.notify();
    }

    fn schedule_draft_prompt_persist(&mut self, cx: &mut Context<Self>) {
        let thread_id = self.thread_id;
        self.draft_prompt_persist_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(DRAFT_PROMPT_PERSIST_DEBOUNCE)
                .await;
            let persist = this.update(cx, |this, cx| {
                let thread = this.root_thread(cx)?;
                let thread = thread.read(cx);
                if !thread.is_draft_thread() {
                    return None;
                }
                let snapshot: Vec<acp_v2::ContentBlock> = thread
                    .draft_prompt()
                    .map(|p| p.to_vec())
                    .unwrap_or_default();
                Some(if snapshot.is_empty() {
                    crate::draft_prompt_store::delete(thread_id, cx)
                } else {
                    crate::draft_prompt_store::write(thread_id, &snapshot, cx)
                })
            });
            if let Ok(Some(persist)) = persist {
                persist.await.log_err();
            }
        }));
    }

    fn authenticate(
        &mut self,
        method: acp_v2::AuthMethodId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(connected) = self.as_connected_mut() else {
            return;
        };
        let connection = connected.connection.clone();
        if !connection.auth_methods().iter().any(|advertised| {
            advertised.method_id() == &method && acp_thread::auth_methods::is_supported(advertised)
        }) {
            return;
        }

        let AuthState::Unauthenticated {
            pending_auth_method,
            ..
        } = &mut connected.auth_state
        else {
            return;
        };

        let agent_telemetry_id = connection.telemetry_id();

        if let Some(login_task) = connection.terminal_auth_task(&method, cx) {
            pending_auth_method.replace(method.clone());

            let project = self.project.clone();
            cx.emit(StateChange);
            cx.notify();
            self.auth_task = Some(cx.spawn_in(window, {
                async move |this, cx| {
                    let result = async {
                        let login = login_task.await?;
                        this.update_in(cx, |_this, window, cx| {
                            Self::spawn_external_agent_login(
                                login,
                                workspace,
                                project,
                                method.clone(),
                                false,
                                window,
                                cx,
                            )
                        })?
                        .await
                    }
                    .await;

                    match &result {
                        Ok(_) => telemetry::event!(
                            "Authenticate Agent Succeeded",
                            agent = agent_telemetry_id
                        ),
                        Err(_) => {
                            telemetry::event!(
                                "Authenticate Agent Failed",
                                agent = agent_telemetry_id,
                            )
                        }
                    }

                    this.update_in(cx, |this, window, cx| {
                        if let Err(err) = result {
                            this.authentication_failed(err, cx);
                        } else {
                            this.authentication_succeeded(window, cx);
                        }
                        this.auth_task.take()
                    })
                    .ok();
                }
            }));
            return;
        }

        pending_auth_method.replace(method.clone());

        let authenticate = connection.authenticate(method, cx);
        cx.emit(StateChange);
        cx.notify();
        self.auth_task = Some(cx.spawn_in(window, {
            async move |this, cx| {
                let result = authenticate.await;

                match &result {
                    Ok(_) => telemetry::event!(
                        "Authenticate Agent Succeeded",
                        agent = agent_telemetry_id
                    ),
                    Err(_) => {
                        telemetry::event!("Authenticate Agent Failed", agent = agent_telemetry_id,)
                    }
                }

                this.update_in(cx, |this, window, cx| {
                    if let Err(err) = result {
                        this.authentication_failed(err, cx);
                    } else {
                        this.authentication_succeeded(window, cx);
                    }
                    this.auth_task.take()
                })
                .ok();
            }
        }));
    }

    fn authentication_failed(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        self.cancel_request_elicitations(cx);
        let message = ProtocolErrorInfo::from_error(&error)
            .map(|info| info.message.to_owned())
            .unwrap_or_else(|| error.to_string());
        if let Some(ConnectedServerState {
            auth_state:
                AuthState::Unauthenticated {
                    pending_auth_method,
                    description,
                },
            connection,
            ..
        }) = self.as_connected_mut()
        {
            pending_auth_method.take();
            *description = Some(agent_error_markdown(
                format!("Sign-in did not complete: {message}").into(),
                connection.protocol_version(),
                cx,
            ));
            cx.emit(StateChange);
        }
        if let Some(view) = self.root_thread_view() {
            view.update(cx, |view, cx| view.handle_thread_error(error, cx));
        }
        cx.notify();
    }

    fn authentication_succeeded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(connected) = self.as_connected_mut() {
            connected.connection.refresh_auth_status(cx);
            if let Some(deferred) = &mut connected.deferred_start {
                if let Some(signed_in) = deferred.signed_in.take() {
                    signed_in.send(()).ok();
                }
                return;
            }
        }
        // Rebuilding the view can drop receipt records and unsent input.
        // Refreshing credentials must not act as a retry.
        if let Some(view) = self
            .root_thread_view()
            .filter(|view| view.read(cx).thread.read(cx).uses_reported_activity())
        {
            if let Some(connected) = self.as_connected_mut() {
                connected.auth_state = AuthState::Ok;
            }
            view.update(cx, |view, cx| view.clear_thread_error(cx));
            cx.emit(StateChange);
            cx.notify();
        } else {
            self.reset(window, cx);
        }
    }

    fn add_subagent_thread_views(
        &mut self,
        parent_session_id: &acp_v2::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(parent_thread) = self
            .thread_view(parent_session_id)
            .map(|view| view.read(cx).thread.clone())
        else {
            return;
        };
        let subagents = parent_thread
            .read(cx)
            .subagents()
            .cloned()
            .collect::<Vec<_>>();
        for subagent in subagents {
            self.add_subagent_thread_view(subagent, window, cx);
        }
        let referenced_subagent_ids =
            subagent_sessions_referenced_by_tool_calls(parent_thread.read(cx))
                .cloned()
                .collect::<Vec<_>>();
        for subagent_id in referenced_subagent_ids {
            self.load_subagent_session(subagent_id, parent_session_id.clone(), cx);
        }
    }

    fn add_subagent_thread_view(
        &mut self,
        subagent: Entity<AcpThread>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(connected) = self.as_connected() else {
            return;
        };
        let subagent_session_id = subagent.read(cx).session_id().clone();
        if connected.threads.contains_key(&subagent_session_id) {
            return;
        }
        let conversation = connected.conversation.clone();
        conversation.update(cx, |conversation, cx| {
            conversation.register_thread(subagent.clone(), cx);
        });
        let view = self.new_thread_view(subagent, conversation, false, None, window, cx);
        if let Some(connected) = self.as_connected_mut() {
            connected.threads.insert(subagent_session_id, view);
        }
    }

    /// Restores a child session that a tool call references but its parent does not
    /// own, such as a native subagent from a thread loaded from the database. Children
    /// the parent already owns are never loaded: ACP forbids loading subagent sessions.
    /// Neither is any session where the subagents RFD applies, since a child referenced
    /// there may still be announced, and loading it first would reject the announcement.
    fn load_subagent_session(
        &mut self,
        subagent_id: acp_v2::SessionId,
        parent_session_id: acp_v2::SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(connected) = self.as_connected() else {
            return;
        };
        if connected.threads.contains_key(&subagent_id)
            || !connected.connection.supports_load_session()
            || connected.connection.announces_subagents()
        {
            return;
        }
        let Some(parent_thread) = connected
            .threads
            .get(&parent_session_id)
            .map(|view| view.read(cx).thread.clone())
        else {
            return;
        };
        if parent_thread.read(cx).subagent(&subagent_id).is_some() {
            return;
        }
        let work_dirs = parent_thread
            .read(cx)
            .work_dirs()
            .cloned()
            .unwrap_or_else(|| self.project.read(cx).default_path_list(cx));

        let subagent_thread_task = connected.connection.clone().load_session(
            subagent_id,
            self.project.clone(),
            work_dirs,
            None,
            cx,
        );

        let parent_thread = parent_thread.downgrade();
        cx.spawn(async move |_, cx| {
            let subagent_thread = subagent_thread_task.await?;
            let registered = parent_thread.update(cx, |parent_thread, cx| {
                parent_thread.register_subagent(subagent_thread, cx);
            });
            if registered.is_err() {
                log::debug!("Subagent parent was released while its session loaded");
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn spawn_external_agent_login(
        login: task::SpawnInTerminal,
        workspace: Entity<Workspace>,
        project: Entity<Project>,
        method: acp_v2::AuthMethodId,
        previous_attempt: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let Some(terminal_panel) = workspace.read(cx).panel::<TerminalPanel>(cx) else {
            return Task::ready(Err(anyhow!("Terminal panel is unavailable")));
        };

        window.spawn(cx, async move |cx| {
            let mut task = project
                .update(cx, |project, cx| {
                    project.agent_server_store().update(cx, |store, cx| {
                        store.prepare_login_command(login.clone(), cx)
                    })
                })
                .await?;
            task.shell = task::Shell::WithArguments {
                program: task.command.take().expect("login command should be set"),
                args: std::mem::take(&mut task.args),
                title_override: None,
            };

            let terminal = terminal_panel
                .update_in(cx, |terminal_panel, window, cx| {
                    terminal_panel.spawn_task(&task, window, cx)
                })?
                .await?;

            let success_patterns = match method.0.as_ref() {
                "claude-login" | GEMINI_TERMINAL_AUTH_METHOD_ID => vec![
                    "Login successful".to_string(),
                    "Type your message".to_string(),
                ],
                _ => Vec::new(),
            };
            if success_patterns.is_empty() {
                // No success patterns specified: wait for the process to exit and check exit code
                let exit_status = terminal
                    .read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx))?
                    .await;

                match exit_status {
                    Some(status) if status.success() => Ok(()),
                    Some(status) => Err(anyhow!(
                        "Login command failed with exit code: {:?}",
                        status.code()
                    )),
                    None => Err(anyhow!("Login command terminated without exit status")),
                }
            } else {
                // Look for specific output patterns to detect successful login
                let mut exit_status = terminal
                    .read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx))?
                    .fuse();

                let logged_in = cx
                    .spawn({
                        let terminal = terminal.clone();
                        async move |cx| {
                            loop {
                                cx.background_executor().timer(Duration::from_secs(1)).await;
                                let content =
                                    terminal.update(cx, |terminal, _cx| terminal.get_content())?;
                                if success_patterns
                                    .iter()
                                    .any(|pattern| content.contains(pattern))
                                {
                                    return anyhow::Ok(());
                                }
                            }
                        }
                    })
                    .fuse();
                futures::pin_mut!(logged_in);
                futures::select_biased! {
                    result = logged_in => {
                        if let Err(e) = result {
                            log::error!("{e}");
                            return Err(anyhow!("exited before logging in"));
                        }
                    }
                    _ = exit_status => {
                        if !previous_attempt
                            && project.read_with(cx, |project, _| project.is_via_remote_server())
                            && method.0.as_ref() == GEMINI_TERMINAL_AUTH_METHOD_ID
                        {
                            return cx
                                .update(|window, cx| {
                                    Self::spawn_external_agent_login(
                                        login,
                                        workspace,
                                        project.clone(),
                                        method,
                                        true,
                                        window,
                                        cx,
                                    )
                                })?
                                .await;
                        }
                        return Err(anyhow!("exited before logging in"));
                    }
                }
                terminal.update(cx, |terminal, _| terminal.kill_active_task())?;
                Ok(())
            }
        })
    }

    pub fn has_user_submitted_prompt(&self, cx: &App) -> bool {
        self.root_thread_view().is_some_and(|active| {
            active
                .read(cx)
                .thread
                .read(cx)
                .entries()
                .iter()
                .any(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
        })
    }

    fn render_auth_required_state(
        &self,
        connection: &Rc<dyn AgentConnection>,
        description: Option<&Entity<Markdown>>,
        pending_auth_method: Option<&acp_v2::AuthMethodId>,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let auth_methods = connection
            .auth_methods()
            .iter()
            .filter(|method| acp_thread::auth_methods::is_supported(method))
            .collect::<Vec<_>>();

        let agent_display_name = self.agent_display_name(connection.as_ref(), cx);

        let show_fallback_description =
            auth_methods.len() > 1 && description.is_none() && pending_auth_method.is_none();

        let auth_buttons = || {
            h_flex().justify_end().flex_wrap().gap_1().children(
                auth_methods.iter().enumerate().rev().map(|(ix, method)| {
                    let (method_id, name) = (method.method_id().clone(), method.name().to_string());
                    let agent_telemetry_id = connection.telemetry_id();

                    Button::new(method_id.0.clone(), name)
                        .label_size(LabelSize::Small)
                        .map(|this| {
                            if ix == 0 {
                                this.style(ButtonStyle::Tinted(TintColor::Accent))
                            } else {
                                this.style(ButtonStyle::Outlined)
                            }
                        })
                        .when_some(method.description(), |this, description| {
                            this.tooltip(crate::ui::description_tooltip(
                                description.into(),
                                connection.description_format(),
                            ))
                        })
                        .on_click({
                            cx.listener(move |this, _, window, cx| {
                                telemetry::event!(
                                    "Authenticate Agent Started",
                                    agent = agent_telemetry_id,
                                    method = method_id.0
                                );

                                this.authenticate(method_id.clone(), window, cx)
                            })
                        })
                }),
            )
        };

        if pending_auth_method.is_some() {
            return Callout::new()
                .icon(IconName::Info)
                .title(format!("Authenticating to {}…", agent_display_name))
                .actions_slot(
                    Icon::new(IconName::ArrowCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(2)
                        .into_any_element(),
                )
                .into_any_element();
        }

        Callout::new()
            .icon(IconName::Info)
            .title(format!("Authenticate to {}", agent_display_name))
            .when(auth_methods.len() == 1, |this| {
                this.actions_slot(auth_buttons())
            })
            .description_slot(
                v_flex()
                    .text_ui(cx)
                    .map(|this| {
                        if show_fallback_description {
                            this.child(
                                Label::new("Choose one of the following authentication options:")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        } else {
                            this.children(description.map(|desc| {
                                self.render_markdown(
                                    desc.clone(),
                                    MarkdownStyle::themed(MarkdownFont::Agent, window, cx),
                                    cx,
                                )
                            }))
                        }
                    })
                    .when(auth_methods.len() > 1, |this| {
                        this.gap_1().child(auth_buttons())
                    }),
            )
            .into_any_element()
    }

    fn sync_request_elicitation_states(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(store) = self.request_elicitation_store() else {
            self.request_elicitation_form_states.clear();
            self.request_elicitation_focus_states.clear();
            return;
        };

        let elicitations = store
            .read(cx)
            .elicitations()
            .iter()
            .map(|elicitation| {
                let is_pending = matches!(elicitation.status, ElicitationStatus::Pending { .. });
                let is_accepted_url = matches!(
                    (&elicitation.status, &elicitation.request.mode),
                    (ElicitationStatus::Accepted, acp_v2::ElicitationMode::Url(_))
                );
                let is_renderable = should_render_elicitation(elicitation);
                (
                    elicitation.id.clone(),
                    is_pending,
                    is_accepted_url,
                    is_renderable,
                    elicitation.request.mode.clone(),
                    elicitation.v1_string_patterns.clone(),
                )
            })
            .collect::<Vec<_>>();

        let known_ids = elicitations
            .iter()
            .map(|(id, _, _, _, _, _)| id.clone())
            .collect::<HashSet<_>>();
        self.request_elicitation_form_states
            .retain(|id, _| known_ids.contains(id));
        self.request_elicitation_focus_states
            .retain(|id, _| known_ids.contains(id));

        let mut newly_added_pending_id = None;

        for (id, is_pending, is_accepted_url, is_renderable, mode, patterns) in elicitations {
            if is_pending
                && let acp_v2::ElicitationMode::Form(form_mode) = &mode
                && !self.request_elicitation_form_states.contains_key(&id)
            {
                self.request_elicitation_form_states.insert(
                    id.clone(),
                    ElicitationFormState::with_v1_string_patterns(
                        &form_mode.requested_schema,
                        patterns,
                        window,
                        cx,
                    ),
                );
            } else if !is_pending {
                self.request_elicitation_form_states.remove(&id);
            }

            if is_renderable {
                let form_state = self.request_elicitation_form_states.get(&id);
                if let Some(existing_focus) = self.request_elicitation_focus_states.get_mut(&id) {
                    existing_focus.sync(&mode, is_pending, is_accepted_url, form_state, cx);
                } else {
                    let focus_state = ElicitationFocusState::new(
                        &mode,
                        is_pending,
                        is_accepted_url,
                        form_state,
                        cx,
                    );
                    self.request_elicitation_focus_states
                        .insert(id.clone(), focus_state);
                    if is_pending && newly_added_pending_id.is_none() {
                        newly_added_pending_id = Some(id);
                    }
                }
            } else {
                self.request_elicitation_focus_states.remove(&id);
            }
        }

        if let Some(id) = newly_added_pending_id
            && self.should_auto_focus_new_request_elicitation(window, cx)
        {
            let view = cx.entity().downgrade();
            window.defer(cx, move |window, cx| {
                view.update(cx, |this, cx| {
                    if this.should_auto_focus_new_request_elicitation(window, cx) {
                        this.focus_request_elicitation(&id, window, cx);
                        this.notify_request_elicitation_renderers(cx);
                    }
                })
                .log_err();
            });
        }
    }

    fn should_auto_focus_new_request_elicitation(&self, window: &Window, cx: &App) -> bool {
        if !self.focus_handle.contains_focused(window, cx) {
            return false;
        }
        if self.is_any_request_elicitation_focused(window, cx) {
            return false;
        }
        if let Some(active_thread) = self.active_thread() {
            let thread_view = active_thread.read(cx);
            if !thread_view.message_editor.read(cx).is_empty(cx)
                || thread_view.is_any_session_elicitation_focused(window, cx)
            {
                return false;
            }
        }
        true
    }

    pub(crate) fn renderable_request_elicitation_ids(&self, cx: &App) -> Vec<ElicitationEntryId> {
        let Some(store) = self.request_elicitation_store() else {
            return Vec::new();
        };
        store
            .read(cx)
            .elicitations()
            .iter()
            .filter(|elicitation| {
                should_render_elicitation(elicitation)
                    && self
                        .request_elicitation_focus_states
                        .contains_key(&elicitation.id)
            })
            .map(|elicitation| elicitation.id.clone())
            .collect()
    }

    pub(crate) fn pending_request_elicitation_ids(&self, cx: &App) -> Vec<ElicitationEntryId> {
        let Some(store) = self.request_elicitation_store() else {
            return Vec::new();
        };
        store
            .read(cx)
            .elicitations()
            .iter()
            .filter(|elicitation| {
                matches!(elicitation.status, ElicitationStatus::Pending { .. })
                    && self
                        .request_elicitation_focus_states
                        .contains_key(&elicitation.id)
            })
            .map(|elicitation| elicitation.id.clone())
            .collect()
    }

    pub(crate) fn is_any_request_elicitation_focused(&self, window: &Window, cx: &App) -> bool {
        self.request_elicitation_focus_states
            .values()
            .any(|focus_state| focus_state.contains_focused(window, cx))
    }

    pub(crate) fn is_request_elicitation_focused(
        &self,
        id: &ElicitationEntryId,
        window: &Window,
        cx: &App,
    ) -> bool {
        self.request_elicitation_focus_states
            .get(id)
            .is_some_and(|focus_state| focus_state.contains_focused(window, cx))
    }

    pub(crate) fn focus_request_elicitation(
        &mut self,
        id: &ElicitationEntryId,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(focus_state) = self.request_elicitation_focus_states.get(id) else {
            return false;
        };
        focus_state.focus_initial(self.request_elicitation_form_states.get_mut(id), window, cx)
    }

    fn focus_elicitation(
        &mut self,
        _action: &FocusElicitation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_thread) = self.active_thread().cloned() {
            window.defer(cx, move |window, cx| {
                active_thread.update(cx, |thread, cx| {
                    thread.focus_elicitation(&FocusElicitation, window, cx);
                });
            });
            return;
        }

        let ids = self.renderable_request_elicitation_ids(cx);
        if ids.is_empty() {
            cx.propagate();
            return;
        }

        let current_ix = ids
            .iter()
            .position(|id| self.is_request_elicitation_focused(id, window, cx));
        let next_ix = current_ix.map_or(0, |ix| (ix + 1) % ids.len());
        self.focus_request_elicitation(&ids[next_ix], window, cx);
        cx.notify();
    }

    fn escape_request_elicitation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active_thread) = self.active_thread().cloned() {
            let editor_focus = active_thread.read(cx).message_editor.focus_handle(cx);
            window.focus(&editor_focus, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
        self.notify_request_elicitation_renderers(cx);
    }

    fn restore_focus_after_request_elicitation(
        &mut self,
        excluded_id: &ElicitationEntryId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_thread) = self.active_thread().cloned() {
            let focused_session = active_thread.update(cx, |thread, cx| {
                thread.focus_first_pending_session_elicitation(excluded_id, window, cx)
            });
            if focused_session {
                return;
            }
        }

        if let Some(next_id) = self
            .pending_request_elicitation_ids(cx)
            .into_iter()
            .find(|id| id != excluded_id)
        {
            self.focus_request_elicitation(&next_id, window, cx);
            self.notify_request_elicitation_renderers(cx);
            return;
        }

        if let Some(active_thread) = self.active_thread().cloned() {
            let editor_focus = active_thread.read(cx).message_editor.focus_handle(cx);
            window.focus(&editor_focus, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
        self.notify_request_elicitation_renderers(cx);
    }

    fn render_request_elicitations(
        &self,
        connection: &Rc<dyn AgentConnection>,
        view: WeakEntity<Self>,
        shortcut_context: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> Vec<AnyElement> {
        let Some(store) = connection.request_elicitations() else {
            return Vec::new();
        };

        let handlers = Self::request_elicitation_card_handlers(view);
        let agent_display_name = self.agent_display_name(connection.as_ref(), cx);

        store
            .read(cx)
            .elicitations()
            .iter()
            .enumerate()
            .filter(|(_, elicitation)| should_render_elicitation(elicitation))
            .map(|(ix, elicitation)| {
                ElicitationCard::new(
                    ix,
                    elicitation,
                    agent_display_name.clone(),
                    self.request_elicitation_form_states.get(&elicitation.id),
                    self.request_elicitation_focus_states.get(&elicitation.id),
                    handlers.clone(),
                )
                .focus_shortcut_context(shortcut_context)
                .render(window, cx)
                .into_any_element()
            })
            .collect()
    }

    fn request_elicitation_card_handlers(view: WeakEntity<Self>) -> ElicitationCardHandlers {
        ElicitationCardHandlers::new(
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.submit_request_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.decline_request_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.cancel_request_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.dismiss_request_url_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |_elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.escape_request_elicitation(window, cx);
                    })
                    .log_err();
                }
            },
            move |_elicitation_id, url, _window, cx| cx.open_url(&url),
            {
                let view = view.clone();
                move |elicitation_id, field_name, value, cx| {
                    view.update(cx, |this, cx| {
                        this.update_request_elicitation_form_state(
                            &elicitation_id,
                            |form| form.set_boolean(&field_name, value),
                            cx,
                        );
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, field_name, value, cx| {
                    view.update(cx, |this, cx| {
                        this.update_request_elicitation_form_state(
                            &elicitation_id,
                            |form| form.set_single_select(&field_name, value),
                            cx,
                        );
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, field_name, value, selected, cx| {
                    view.update(cx, |this, cx| {
                        this.update_request_elicitation_form_state(
                            &elicitation_id,
                            |form| form.set_multi_select(&field_name, value, selected),
                            cx,
                        );
                    })
                    .log_err();
                }
            },
            move |elicitation_id, direction, window, cx| {
                view.update(cx, |this, cx| {
                    this.step_request_elicitation(elicitation_id, direction, window, cx);
                })
                .log_err();
            },
        )
    }

    fn step_request_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        direction: ElicitationStepDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = self
            .request_elicitation_form_states
            .get_mut(&elicitation_id)
            && form.step(direction)
        {
            if let Some(focus_state) = self.request_elicitation_focus_states.get(&elicitation_id) {
                focus_state.focus_initial(Some(form), window, cx);
            }
            self.notify_request_elicitation_renderers(cx);
        }
    }

    fn update_request_elicitation_form_state(
        &mut self,
        elicitation_id: &ElicitationEntryId,
        update: impl FnOnce(&mut ElicitationFormState),
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = self.request_elicitation_form_states.get_mut(elicitation_id) {
            update(form);
            self.notify_request_elicitation_renderers(cx);
        }
    }

    fn notify_request_elicitation_renderers(&self, cx: &mut Context<Self>) {
        if let Some(active_thread) = self.active_thread().cloned() {
            active_thread.update(cx, |_thread, cx| cx.notify());
        }
        cx.notify();
    }

    fn submit_request_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = self.request_elicitation_store() else {
            return;
        };

        let mode = store
            .read(cx)
            .elicitation(&elicitation_id)
            .map(|(_, elicitation)| elicitation.request.mode.clone());
        let Some(mode) = mode else {
            return;
        };

        match mode {
            acp_v2::ElicitationMode::Form(mode) => {
                let Some(state) = self
                    .request_elicitation_form_states
                    .get_mut(&elicitation_id)
                else {
                    return;
                };
                let Some(submission) = state.begin_submission(cx) else {
                    return;
                };
                let schema = mode.requested_schema;
                let validation_task = cx.background_spawn(async move {
                    let result = submission.validate(&schema);
                    (submission, result)
                });
                self.notify_request_elicitation_renderers(cx);
                cx.spawn_in(window, async move |this, cx| {
                    let (submission, result) = validation_task.await;
                    this.update_in(cx, |this, window, cx| {
                        let is_current = this
                            .request_elicitation_form_states
                            .get_mut(&elicitation_id)
                            .is_some_and(|state| {
                                state.validation_matches_current_values(&submission, cx)
                            });
                        if !is_current {
                            this.notify_request_elicitation_renderers(cx);
                            return;
                        }
                        match result {
                            Ok(content) => {
                                let should_restore_focus =
                                    this.focus_handle.contains_focused(window, cx);
                                this.respond_to_request_elicitation(
                                    elicitation_id.clone(),
                                    acp_v2::CreateElicitationResponse::new(
                                        acp_v2::ElicitationAction::Accept(
                                            acp_v2::ElicitationAcceptAction::new().content(content),
                                        ),
                                    ),
                                    cx,
                                );
                                if should_restore_focus {
                                    this.restore_focus_after_request_elicitation(
                                        &elicitation_id,
                                        window,
                                        cx,
                                    );
                                }
                            }
                            Err(errors) => {
                                if let Some(state) = this
                                    .request_elicitation_form_states
                                    .get_mut(&elicitation_id)
                                {
                                    if let Some(focus_state) =
                                        this.request_elicitation_focus_states.get(&elicitation_id)
                                    {
                                        focus_state.focus_first_error(
                                            &errors,
                                            Some(state),
                                            window,
                                            cx,
                                        );
                                    }
                                    state.set_errors(errors);
                                    this.notify_request_elicitation_renderers(cx);
                                }
                            }
                        }
                    })
                    .log_err();
                })
                .detach();
            }
            acp_v2::ElicitationMode::Url(_) => {
                let should_restore_focus = self.focus_handle.contains_focused(window, cx);
                self.respond_to_request_elicitation(
                    elicitation_id.clone(),
                    acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
                        acp_v2::ElicitationAcceptAction::new(),
                    )),
                    cx,
                );
                if should_restore_focus {
                    self.restore_focus_after_request_elicitation(&elicitation_id, window, cx);
                }
            }
            _ => {}
        }
    }

    fn decline_request_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_restore_focus = self.focus_handle.contains_focused(window, cx);
        self.respond_to_request_elicitation(
            elicitation_id.clone(),
            acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Decline),
            cx,
        );
        if should_restore_focus {
            self.restore_focus_after_request_elicitation(&elicitation_id, window, cx);
        }
    }

    fn cancel_request_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_restore_focus = self.focus_handle.contains_focused(window, cx);
        self.respond_to_request_elicitation(
            elicitation_id.clone(),
            acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Cancel),
            cx,
        );
        if should_restore_focus {
            self.restore_focus_after_request_elicitation(&elicitation_id, window, cx);
        }
    }

    fn dismiss_request_url_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_restore_focus = self.focus_handle.contains_focused(window, cx);
        self.request_elicitation_form_states.remove(&elicitation_id);
        self.request_elicitation_focus_states
            .remove(&elicitation_id);
        if let Some(store) = self.request_elicitation_store() {
            store.update(cx, |store, cx| {
                store.cancel_elicitation(&elicitation_id, cx);
            });
        }
        if should_restore_focus {
            self.restore_focus_after_request_elicitation(&elicitation_id, window, cx);
        }
        self.notify_request_elicitation_renderers(cx);
    }

    fn respond_to_request_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        response: acp_v2::CreateElicitationResponse,
        cx: &mut Context<Self>,
    ) {
        self.request_elicitation_form_states.remove(&elicitation_id);
        let is_accepted_url = matches!(response.action, acp_v2::ElicitationAction::Accept(_))
            && self.request_elicitation_store().is_some_and(|store| {
                store
                    .read(cx)
                    .elicitation(&elicitation_id)
                    .is_some_and(|(_, elicitation)| {
                        matches!(elicitation.request.mode, acp_v2::ElicitationMode::Url(_))
                    })
            });
        if !is_accepted_url {
            self.request_elicitation_focus_states
                .remove(&elicitation_id);
        }
        if let Some(store) = self.request_elicitation_store() {
            store.update(cx, |store, cx| {
                store.respond_to_elicitation(&elicitation_id, response, cx);
            });
        }
        cx.notify();
    }

    fn cancel_request_elicitations(&mut self, cx: &mut App) {
        self.request_elicitation_form_states.clear();
        self.request_elicitation_focus_states.clear();
        if let Some(store) = self.request_elicitation_store() {
            store.update(cx, |store, cx| store.clear(cx));
        }
    }

    fn clear_resolved_request_elicitations(&mut self, cx: &mut App) {
        if let Some(connection) = self.request_elicitation_connection() {
            self.clear_resolved_request_elicitations_for_connection(&connection, cx);
        }
    }

    fn clear_resolved_request_elicitations_for_connection(
        &mut self,
        connection: &Rc<dyn AgentConnection>,
        cx: &mut App,
    ) {
        let Some(store) = connection.request_elicitations() else {
            return;
        };
        let cleared_ids = store.update(cx, |store, cx| store.clear_resolved(cx));
        for id in cleared_ids {
            self.request_elicitation_form_states.remove(&id);
            self.request_elicitation_focus_states.remove(&id);
        }
    }

    fn emit_load_error_telemetry(&self, error: &LoadError) {
        let error_kind = match error {
            LoadError::Unsupported { .. } => "unsupported",
            LoadError::FailedToInstall(_) => "failed_to_install",
            LoadError::Exited { .. } => "exited",
            LoadError::Other(_) => "other",
        };

        let agent_name = self.agent.agent_id();

        telemetry::event!(
            "Agent Panel Error Shown",
            agent = agent_name,
            kind = error_kind,
            message = error.to_string(),
        );
    }

    fn copy_saved_input_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| "copy-saved-agent-input".into())
            .child(
                Button::new("copy-saved-agent-input", "Copy Saved Input")
                    .tooltip(Tooltip::text(
                        "Copy the original content and receipt evidence as JSON",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        match ThreadRecovery::to_json(
                            this.root_session_id.as_ref(),
                            this.recovery.as_ref(),
                            &this.saved_submissions,
                        ) {
                            Ok(saved) => {
                                cx.write_to_clipboard(ClipboardItem::new_string(saved));
                            }
                            Err(error) => this.handle_load_error(
                                LoadError::Other(
                                    format!("Failed to copy saved input: {error}").into(),
                                ),
                                window,
                                cx,
                            ),
                        }
                    })),
            )
    }

    fn render_load_error(
        &self,
        e: &LoadError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (title, message) = match e {
            LoadError::Unsupported {
                command: path,
                current_version,
                minimum_version,
            } => {
                return self.render_unsupported(path, current_version, minimum_version, window, cx);
            }
            LoadError::FailedToInstall(msg) => ("Failed to Install", msg.to_string()),
            LoadError::Exited { status, stderr } => {
                let mut message = format!("Server exited with status {status}");
                if let Some(stderr) = stderr {
                    message.push_str("\n");
                    message.push_str(stderr);
                };
                ("Failed to Launch", message)
            }
            LoadError::Other(msg) => ("Failed to Launch", msg.to_string()),
        };

        let action_slot = h_flex()
            .gap_1()
            .child(
                Button::new("retry-agent-launch", "Retry")
                    .tooltip(Tooltip::text("Try to load the thread again"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.retry_load(window, cx);
                    })),
            )
            .child(self.create_copy_button(message.clone()))
            .into_any_element();

        Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircleFilled)
            .title(title)
            .description(message)
            .actions_slot(action_slot)
            .into_any_element()
    }

    fn render_unsupported(
        &self,
        path: &SharedString,
        version: &SharedString,
        minimum_version: &SharedString,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (heading_label, description_label) = (
            format!("Upgrade {} to work with Zed", self.agent.agent_id()),
            if version.is_empty() {
                format!(
                    "Currently using {}, which does not report a valid --version",
                    path,
                )
            } else {
                format!(
                    "Currently using {}, which is only version {} (need at least {minimum_version})",
                    path, version
                )
            },
        );

        v_flex()
            .w_full()
            .p_3p5()
            .gap_2p5()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .bg(linear_gradient(
                180.,
                linear_color_stop(cx.theme().status().info_background.opacity(0.), 0.),
                linear_color_stop(cx.theme().colors().editor_background.opacity(0.4), 4.),
            ))
            .child(
                v_flex().gap_0p5().child(Label::new(heading_label)).child(
                    Label::new(description_label)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
            )
            .into_any_element()
    }

    pub(crate) fn as_native_connection(
        &self,
        cx: &App,
    ) -> Option<Rc<agent::NativeAgentConnection>> {
        self.root_thread(cx)?
            .read(cx)
            .connection()
            .clone()
            .downcast()
    }

    pub fn as_native_thread(&self, cx: &App) -> Option<Entity<agent::Thread>> {
        self.as_native_connection(cx)?
            .thread(self.root_session_id.as_ref()?, cx)
    }

    fn render_markdown(
        &self,
        markdown: Entity<Markdown>,
        style: MarkdownStyle,
        cx: &App,
    ) -> MarkdownElement {
        render_agent_markdown(
            markdown,
            style,
            &self.workspace,
            &self.code_span_resolver,
            cx,
        )
    }

    fn notify_with_sound(
        &mut self,
        caption: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(feature = "audio")]
        self.play_notification_sound(window, cx);
        self.show_notification(caption, window, cx);
    }

    fn notify_for_action(
        &mut self,
        caption: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let had_notification = self.notification_tag.is_some();
        self.notify_with_sound(caption, window, cx);
        if !had_notification && self.notification_tag.is_some() {
            self.notification_for_action = true;
        }
    }

    fn is_visible(&self, multi_workspace: &Entity<MultiWorkspace>, cx: &Context<Self>) -> bool {
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };

        let multi_workspace = multi_workspace.read(cx);
        multi_workspace.sidebar_open() && multi_workspace.is_threads_list_view_active(cx)
            || multi_workspace.workspace() == &workspace
                && self.is_visible_in_agent_panel(&workspace, cx)
    }

    fn is_visible_in_agent_panel(&self, workspace: &Entity<Workspace>, cx: &Context<Self>) -> bool {
        AgentPanel::is_visible(workspace, cx)
            && workspace
                .read(cx)
                .panel::<AgentPanel>(cx)
                .is_some_and(|panel| {
                    panel
                        .read(cx)
                        .visible_conversation_view()
                        .map(|conversation_view| conversation_view.entity_id())
                        == Some(cx.entity_id())
                })
    }

    fn agent_status_visible(&self, window: &Window, cx: &Context<Self>) -> bool {
        if !window.is_window_active() {
            return false;
        }

        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
            self.is_visible(&multi_workspace, cx)
        } else {
            self.workspace
                .upgrade()
                .is_some_and(|workspace| self.is_visible_in_agent_panel(&workspace, cx))
        }
    }

    #[cfg(feature = "audio")]
    fn play_notification_sound(&self, window: &Window, cx: &mut Context<Self>) {
        let visible = window.is_window_active()
            && if let Some(mw) = window.root::<MultiWorkspace>().flatten() {
                self.is_visible(&mw, cx)
            } else {
                self.workspace
                    .upgrade()
                    .is_some_and(|workspace| self.is_visible_in_agent_panel(&workspace, cx))
            };
        let settings = AgentSettings::get_global(cx);
        if settings.play_sound_when_agent_done.should_play(visible) {
            Audio::play_sound(Sound::AgentDone, cx);
        }
    }

    fn show_notification(
        &mut self,
        caption: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.notification_tag.is_some() {
            return;
        }

        let settings = AgentSettings::get_global(cx);

        let should_notify = !self.agent_status_visible(window, cx);

        if !should_notify {
            return;
        }

        let Some(root_thread) = self.root_thread_view() else {
            return;
        };
        let root_thread = root_thread.read(cx).thread.read(cx);
        let root_thread_id = self.thread_id;
        let root_work_dirs = root_thread.work_dirs().cloned();
        let root_title = self.title_override(cx).or_else(|| root_thread.title());

        let title = root_title
            .clone()
            .unwrap_or_else(|| self.agent.agent_id().0);

        if settings.notify_when_agent_waiting != NotifyWhenAgentWaiting::Never {
            window.request_attention();
            self.post_system_notification(
                caption.into(),
                title,
                root_thread_id,
                root_work_dirs,
                root_title,
                window,
                cx,
            );
        }
    }

    fn dismiss_notification_if_resumed(&mut self, request_resolved: bool, cx: &mut Context<Self>) {
        if self.notification_tag.is_none() {
            return;
        }
        let Some(connected) = self.as_connected() else {
            return;
        };
        let root_state = self.root_session_id.as_ref().and_then(|session_id| {
            connected.threads.get(session_id).map(|view| {
                let thread = view.read(cx).thread.read(cx);
                (
                    thread.foreground_activity(),
                    thread.uses_reported_activity(),
                )
            })
        });
        // Local permission settlement can complete the turn without exposing a Running
        // transition. A reported RequiresAction state, however, remains authoritative
        // until the agent reports progress.
        if !matches!(root_state, Some((ForegroundActivity::Running, _)))
            && !(request_resolved
                && self.notification_for_action
                && matches!(
                    root_state,
                    Some((ForegroundActivity::Idle, _))
                        | Some((ForegroundActivity::RequiresAction, false))
                ))
        {
            return;
        }
        let still_waiting = connected.threads.values().any(|view| {
            let thread = view.read(cx).thread.read(cx);
            thread.uses_reported_activity()
                && thread.foreground_activity() == ForegroundActivity::RequiresAction
                || thread.pending_permission_requests().next().is_some()
                || thread.entries().iter().any(|entry| {
                    let AgentThreadEntry::Elicitation(id) = entry else {
                        return false;
                    };
                    thread.elicitation(id).is_some_and(|(_, elicitation)| {
                        matches!(elicitation.status, ElicitationStatus::Pending { .. })
                    })
                })
        });
        if !still_waiting {
            self.dismiss_notifications(cx);
        }
    }

    fn post_system_notification(
        &mut self,
        caption: SharedString,
        title: SharedString,
        root_thread_id: ThreadId,
        root_work_dirs: Option<PathList>,
        root_title: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tag = NotificationTag::new(format!("agent-thread-{:?}", cx.entity_id()));
        let workspace = self.workspace.clone();
        let agent = self.connection_key.clone();
        let view = cx.weak_entity();
        let handle = window.window_handle().downcast::<MultiWorkspace>();
        let project_name = workspace.upgrade().and_then(|workspace| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).root_name_str().to_string())
        });
        let body = match project_name {
            Some(project_name) => format!("{caption} · {project_name}").into(),
            None => caption,
        };
        super::system_notifications::show(cx, tag.clone(), title, body, move |cx| {
            if let Some(view) = view.upgrade() {
                view.update(cx, |view, cx| {
                    view.dismiss_notifications(cx);
                });
            }
            let Some(handle) = handle else { return };
            cx.activate(true);
            handle
                .update(cx, |multi_workspace, window, cx| {
                    window.activate_window();
                    if let Some(workspace) = workspace.upgrade() {
                        multi_workspace.activate(workspace.clone(), None, window, cx);
                        workspace.update(cx, |workspace, cx| {
                            workspace.reveal_panel::<AgentPanel>(window, cx);
                            if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                                panel.update(cx, |panel, cx| {
                                    panel.load_agent_thread(
                                        agent,
                                        root_thread_id,
                                        root_work_dirs,
                                        root_title,
                                        true,
                                        AgentThreadSource::AgentPanel,
                                        window,
                                        cx,
                                    );
                                });
                            }
                            workspace.focus_panel::<AgentPanel>(window, cx);
                        });
                    }
                })
                .log_err();
        });
        self.notification_tag = Some(tag);
        let dismiss_if_visible =
            |this: &mut ConversationView,
             window: &mut Window,
             cx: &mut Context<ConversationView>| {
                if this.agent_status_visible(window, cx) {
                    this.dismiss_notifications(cx);
                }
            };
        self.notification_subscriptions
            .push(cx.observe_window_activation(window, dismiss_if_visible));
        if let Some(multi_workspace) = window.root::<MultiWorkspace>().flatten() {
            self.notification_subscriptions.push(cx.observe_in(
                &multi_workspace,
                window,
                move |this, _, window, cx| dismiss_if_visible(this, window, cx),
            ));
        }
        if let Some(panel) = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx))
        {
            self.notification_subscriptions.push(cx.subscribe_in(
                &panel,
                window,
                move |this, _, event: &AgentPanelEvent, window, cx| {
                    if matches!(
                        event,
                        AgentPanelEvent::ActiveViewChanged | AgentPanelEvent::ActiveViewFocused
                    ) {
                        dismiss_if_visible(this, window, cx);
                    }
                },
            ));
        }
    }

    pub(crate) fn dismiss_notifications(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(tag) = self.notification_tag.take() else {
            return false;
        };
        self.notification_for_action = false;
        super::system_notifications::dismiss(cx, &tag);
        self.notification_subscriptions.clear();
        true
    }

    fn agent_ui_font_size_changed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(entry_view_state) = self
            .active_thread()
            .map(|active| active.read(cx).entry_view_state.clone())
        {
            entry_view_state.update(cx, |entry_view_state, cx| {
                entry_view_state.agent_ui_font_size_changed(cx);
            });
        }
    }

    fn invalidate_mermaid_caches(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let current_theme_id = cx.theme().id.clone();
        if self.last_theme_id.as_ref() == Some(&current_theme_id) {
            return;
        }
        self.last_theme_id = Some(current_theme_id);

        if let Some(connected) = self.as_connected() {
            let threads: Vec<_> = connected
                .conversation
                .read(cx)
                .threads
                .values()
                .cloned()
                .collect();
            for thread in threads {
                thread.update(cx, |thread, cx| {
                    thread.invalidate_mermaid_caches(cx);
                });
            }
        }
    }

    pub(crate) fn insert_dragged_files(
        &self,
        paths: Vec<project::ProjectPath>,
        added_worktrees: Vec<Entity<project::Worktree>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_thread) = self.active_thread() {
            active_thread.update(cx, |thread, cx| {
                thread.message_editor.update(cx, |editor, cx| {
                    editor.insert_dragged_files(paths, added_worktrees, window, cx);
                    editor.focus_handle(cx).focus(window, cx);
                })
            });
        }
    }

    pub(crate) fn has_pending_selections(&self) -> bool {
        !self.pending_selections.is_empty()
    }

    /// Inserts the selected text into the message editor or the message being
    /// edited, if any. Queues the selection until an editor is available.
    pub(crate) fn insert_selection(
        &mut self,
        selection: AgentContextSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_thread) = self.active_thread() {
            active_thread.update(cx, |thread, cx| {
                thread.active_editor(cx).update(cx, |editor, cx| {
                    editor.insert_selections(selection, window, cx);
                })
            });
        } else {
            self.pending_selections.push(selection);
            cx.notify();
        }
    }

    fn current_model_name(&self, cx: &App) -> SharedString {
        // For native agent (Zed Agent), use the specific model name (e.g., "Claude 3.5 Sonnet")
        // For ACP agents, use the agent name (e.g., "Claude Agent", "Gemini CLI")
        // This provides better clarity about what refused the request
        if self.as_native_connection(cx).is_some() {
            self.root_thread_view()
                .and_then(|active| active.read(cx).model_selector.clone())
                .and_then(|selector| selector.read(cx).active_model(cx))
                .map(|model| model.name.clone())
                .unwrap_or_else(|| SharedString::from("The model"))
        } else {
            // ACP agent - use the agent name (e.g., "Claude Agent", "Gemini CLI")
            self.agent.agent_id().0
        }
    }

    fn create_copy_button(&self, message: impl Into<String>) -> impl IntoElement {
        let message = message.into();

        CopyButton::new("copy-error-message", message).tooltip_label("Copy Error Message")
    }

    pub(crate) fn reauthenticate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_request_elicitations(cx);
        if let Some(active) = self.root_thread_view() {
            active.update(cx, |active, cx| active.clear_thread_error(cx));
        }
        let this = cx.weak_entity();
        let Some(connection) = self.as_connected().map(|c| c.connection.clone()) else {
            debug_panic!("This should not be possible");
            return;
        };
        window.defer(cx, |window, cx| {
            Self::handle_auth_required(this, AuthRequired::new(), connection, None, window, cx);
        })
    }

    pub(crate) fn logout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.supports_logout() {
            return;
        }

        if let Some(active) = self.root_thread_view() {
            active.update(cx, |active, cx| active.clear_thread_error(cx));
        }
        let Some(connection) = self
            .as_connected()
            .map(|connected| connected.connection.clone())
        else {
            return;
        };
        let logout = connection.logout(cx);
        self.auth_task = Some(cx.spawn_in(window, {
            async move |this, cx| {
                let result = logout.await;
                this.update_in(cx, |this, window, cx| {
                    if let Err(err) = result {
                        if let Some(active) = this.root_thread_view() {
                            active.update(cx, |active, cx| active.handle_thread_error(err, cx));
                        }
                    } else {
                        this.cancel_request_elicitations(cx);
                        if let Some(connected) = this.as_connected_mut() {
                            connected.connection.refresh_auth_status(cx);
                            connected.auth_state = AuthState::Unauthenticated {
                                description: None,
                                pending_auth_method: None,
                            };
                            cx.emit(StateChange);
                            if let Some(view) = connected.active_view()
                                && view
                                    .read(cx)
                                    .message_editor
                                    .focus_handle(cx)
                                    .is_focused(window)
                            {
                                this.focus_handle.focus(window, cx)
                            }
                            cx.notify();
                        }
                    }
                    drop(this.auth_task.take());
                })
                .ok();
            }
        }));
    }
}

fn loading_contents_spinner(size: IconSize) -> AnyElement {
    Icon::new(IconName::LoadCircle)
        .size(size)
        .color(Color::Accent)
        .with_rotate_animation(3)
        .into_any_element()
}

fn native_available_skills(
    native_connection: &agent::NativeAgentConnection,
    session_id: &acp_v2::SessionId,
    cx: &App,
) -> Vec<AvailableSkill> {
    native_connection
        .available_skills(session_id, cx)
        .into_iter()
        .map(|skill| AvailableSkill {
            name: skill.name.into(),
            description: skill.description.into(),
            source: skill.source,
            skill_file_path: skill.skill_file_path,
            warning: skill.warning,
        })
        .collect()
}

fn placeholder_text(agent_name: &str, has_commands: bool) -> String {
    if agent_name == agent::ZED_AGENT_ID.as_ref() {
        format!(
            "Message the {}, @ to include context, / for commands",
            agent_name
        )
    } else if has_commands {
        format!(
            "Message {} — @ to include context, / for commands",
            agent_name
        )
    } else {
        format!("Message {} — @ to include context", agent_name)
    }
}

impl Focusable for ConversationView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.active_thread() {
            Some(thread) => thread.read(cx).focus_handle(cx),
            None => self.focus_handle.clone(),
        }
    }
}

impl ConversationView {
    pub(crate) fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.active_thread()
            .map(|thread| thread.read(cx).activation_focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl ConversationView {
    /// Expands a tool call so its content is visible.
    /// This is primarily useful for visual testing.
    pub fn expand_tool_call(&mut self, tool_call_id: acp_v2::ToolCallId, cx: &mut Context<Self>) {
        if let Some(active) = self.active_thread() {
            active.update(cx, |active, cx| {
                active.entry_view_state.update(cx, |state, _cx| {
                    state.expand_tool_call(tool_call_id);
                });
            });
            cx.notify();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_updated_at(&mut self, updated_at: Instant, cx: &mut Context<Self>) {
        let Some(connected) = self.as_connected_mut() else {
            return;
        };

        connected.conversation.update(cx, |conversation, _cx| {
            conversation.updated_at = Some(updated_at);
        });
    }
}

impl Render for ConversationView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_request_elicitation_states(window, cx);
        let request_elicitation_connection = self.request_elicitation_connection();
        let active_thread_renders_request_elicitations =
            self.active_thread_renders_request_elicitations();
        let content = match &self.server_state {
            ServerState::Loading { .. } => {
                let label_text = self
                    .loading_status
                    .clone()
                    .unwrap_or_else(|| "Loading…".into());
                v_flex()
                    .flex_1()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new(label_text).color(Color::Muted).with_animation(
                            "loading-agent-label",
                            Animation::new(Duration::from_secs(2))
                                .repeat()
                                .with_easing(pulsating_between(0.3, 0.7)),
                            |label, delta| label.alpha(delta),
                        ),
                    )
                    .into_any()
            }
            ServerState::LoadError { error: e, .. } => v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_end()
                .child(self.render_load_error(e, window, cx))
                .into_any(),
            ServerState::Connected(ConnectedServerState {
                connection,
                auth_state:
                    AuthState::Unauthenticated {
                        description,
                        pending_auth_method,
                    },
                ..
            }) => v_flex()
                .flex_1()
                .size_full()
                .justify_end()
                .child(self.render_auth_required_state(
                    connection,
                    description.as_ref(),
                    pending_auth_method.as_ref(),
                    window,
                    cx,
                ))
                .into_any_element(),
            ServerState::Connected(connected) => {
                if let Some(view) = connected.active_view() {
                    view.clone().into_any_element()
                } else {
                    debug_panic!("This state should never be reached");
                    div().into_any_element()
                }
            }
        };

        v_flex()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::focus_elicitation))
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(v_flex().flex_1().min_h_0().child(content))
            .when(self.has_saved_input(), |this| {
                let unconfirmed = self.saved_submissions.iter()
                    .chain(self.recovery.iter().flat_map(|recovery| &recovery.submissions))
                    .any(|submission| matches!(submission.state, acp_thread::SubmissionState::Disconnected { receipt: None }));
                this.child(
                    h_flex()
                        .p_2()
                        .gap_2()
                        .flex_wrap()
                        .when(unconfirmed, |this| this.child(
                            div().debug_selector(|| "saved-input-outcome-unknown".into())
                                .child(Label::new("Some messages were not confirmed. The agent may already have acted on them. Zed has not sent them again.").size(LabelSize::Small))
                        ))
                        .child(self.copy_saved_input_button(cx))
                        .when(
                            !self.saved_submissions.is_empty()
                                || self.recovery.as_ref().is_some_and(|recovery| !recovery.submissions.is_empty()),
                            |this| {
                                this.child(
                                    div()
                                        .debug_selector(|| "discard-saved-agent-submissions".into())
                                        .child(
                                            Button::new("discard-saved-agent-submissions", "Discard Saved Submissions")
                                                .tooltip(Tooltip::text("Discard local copies only; does not cancel agent work"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.saved_submissions.clear();
                                                    if let Some(recovery) = &mut this.recovery {
                                                        recovery.submissions.clear();
                                                    }
                                                    cx.notify();
                                                })),
                                        ),
                                )
                            },
                        ),
                )
            })
            .when(!active_thread_renders_request_elicitations, |this| {
                this.children(request_elicitation_connection.as_ref().map_or_else(
                    Vec::new,
                    |connection| {
                        self.render_request_elicitations(
                            connection,
                            cx.entity().downgrade(),
                            &self.focus_handle,
                            window,
                            cx,
                        )
                    },
                ))
            })
    }
}

fn render_agent_markdown(
    markdown: Entity<Markdown>,
    style: MarkdownStyle,
    workspace: &WeakEntity<Workspace>,
    code_span_resolver: &AgentCodeSpanResolver,
    cx: &App,
) -> MarkdownElement {
    let workspace = workspace.clone();
    let worktree_roots = code_span_resolver.worktree_roots(cx);
    let resolver = code_span_resolver.clone();
    MarkdownElement::new(markdown, style)
        .code_block_renderer(markdown::CodeBlockRenderer::Default {
            copy_button_visibility: markdown::CopyButtonVisibility::VisibleOnHover,
            wrap_button_visibility: markdown::WrapButtonVisibility::VisibleOnHover,
            border: false,
        })
        .image_resolver(move |dest_url, _cx| resolve_agent_image(dest_url, &worktree_roots))
        .on_url_click(move |text, window, cx| {
            thread_view::open_link(text, &workspace, window, cx);
        })
        .on_code_span_link(move |text, cx| resolver.try_resolve(text, cx))
}

/// Shared, cloneable handle for resolving inline markdown code spans like
/// `` `src/main.rs:42` `` to clickable workspace file links.
#[derive(Clone)]
pub(crate) struct AgentCodeSpanResolver {
    inner: Arc<AgentCodeSpanResolverInner>,
}

/// Maximum number of memoized code-span resolutions kept in the cache.
const CODE_SPAN_CACHE_CAPACITY: NonZeroUsize = match NonZeroUsize::new(2048) {
    Some(n) => n,
    None => unreachable!(),
};

struct AgentCodeSpanResolverInner {
    project: WeakEntity<Project>,
    cache: Mutex<LruCache<Arc<str>, Option<SharedString>>>,
}

impl AgentCodeSpanResolver {
    pub(crate) fn new(project: &WeakEntity<Project>, _cx: &App) -> Self {
        Self {
            inner: Arc::new(AgentCodeSpanResolverInner {
                project: project.clone(),
                cache: Mutex::new(LruCache::new(CODE_SPAN_CACHE_CAPACITY)),
            }),
        }
    }

    pub(crate) fn clear_cache(&self) {
        self.inner.cache.lock().clear();
    }

    /// Absolute paths of every current worktree.
    /// Used by the markdown image resolver, which needs the same set of roots.
    fn worktree_roots(&self, cx: &App) -> Vec<PathBuf> {
        self.inner
            .project
            .upgrade()
            .map(|project| {
                project
                    .read(cx)
                    .visible_worktrees(cx)
                    .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn try_resolve(&self, text: &str, cx: &App) -> Option<SharedString> {
        let trimmed = sanitize_path_text(text.trim());
        if !Self::is_path_like(trimmed) {
            return None;
        }

        if let Some(cached) = self.inner.cache.lock().get(trimmed).cloned() {
            return cached;
        }

        let resolved = self.resolve_uncached(trimmed, cx);
        self.inner
            .cache
            .lock()
            .push(Arc::from(trimmed), resolved.clone());
        resolved
    }

    fn resolve_uncached(&self, trimmed: &str, cx: &App) -> Option<SharedString> {
        let path_with_position = PathWithPosition::parse_str(trimmed);
        let candidate_path = &path_with_position.path;
        if candidate_path.as_os_str().is_empty() {
            return None;
        }

        let project = self.inner.project.upgrade()?;
        let project = project.read(cx);
        for worktree in project.visible_worktrees(cx) {
            let worktree = worktree.read(cx);
            for relative_path in Self::candidate_relative_paths(
                candidate_path,
                &worktree.abs_path(),
                worktree.path_style(),
            ) {
                let project_path = ProjectPath {
                    worktree_id: worktree.id(),
                    path: relative_path.clone(),
                };
                let Some(entry) = project.entry_for_path(&project_path, cx) else {
                    continue;
                };
                if !entry.is_file() {
                    continue;
                }

                let abs_path = worktree.absolutize(&relative_path);
                let mention = match path_with_position.row.and_then(|row| row.checked_sub(1)) {
                    Some(line) => MentionUri::Selection {
                        abs_path: Some(abs_path),
                        line_range: line..=line,
                        column: path_with_position
                            .column
                            .map(|column| column.saturating_sub(1)),
                    },
                    None => MentionUri::File { abs_path },
                };

                return Some(mention.to_uri().to_string().into());
            }
        }

        None
    }

    fn candidate_relative_paths(
        path: &Path,
        worktree_abs_path: &Path,
        path_style: PathStyle,
    ) -> Vec<Arc<RelPath>> {
        let relative_path: Option<Arc<RelPath>> = if path_style.is_absolute(path) {
            path_style
                .strip_prefix(path, worktree_abs_path)
                .ok()
                .and_then(|path| RelPath::new(path, path_style).ok())
                .map(std::borrow::Cow::into_owned)
                .map(Into::into)
        } else {
            RelPath::new(path, path_style)
                .ok()
                .map(std::borrow::Cow::into_owned)
                .map(Into::into)
        };

        let Some(relative_path) = relative_path else {
            return Vec::new();
        };

        let mut paths = vec![relative_path.clone()];
        if let Some(root_name) = worktree_abs_path.file_name().and_then(|name| name.to_str())
            && let Ok(root_name) = RelPath::new(Path::new(root_name), path_style)
            && let Ok(stripped) = relative_path.strip_prefix(root_name.as_ref())
            && !stripped.is_empty()
        {
            paths.push(Arc::from(stripped));
        }
        paths
    }

    fn is_path_like(text: &str) -> bool {
        if text.len() < 3
            || text.contains("://")
            || text.contains('|')
            || text.chars().any(char::is_control)
            || text.chars().all(|character| character.is_ascii_digit())
        {
            return false;
        }

        let path = PathWithPosition::parse_str(text).path;
        let path_text = path.to_string_lossy();
        if path_text.contains('/') || path_text.contains('\\') {
            return true;
        }

        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| !extension.is_empty())
    }
}

fn plan_summary_label(stats: &acp_thread::PlanStats<'_>, entry_count: usize) -> String {
    if stats.pending == 0 {
        if stats.cancelled == 0 {
            "All Done"
        } else if stats.completed == 0 {
            "Cancelled"
        } else {
            "Finished"
        }
        .to_owned()
    } else if stats.completed == 0 {
        format!("{entry_count} Tasks")
    } else {
        format!("{}/{entry_count}", stats.completed)
    }
}

fn plan_label_markdown_style(
    status: &acp_v2::PlanEntryStatus,
    window: &Window,
    cx: &App,
) -> MarkdownStyle {
    let default_md_style = MarkdownStyle::themed(MarkdownFont::Agent, window, cx);

    MarkdownStyle {
        base_text_style: TextStyle {
            color: cx.theme().colors().text_muted,
            strikethrough: if matches!(status, acp_v2::PlanEntryStatus::Completed) {
                Some(gpui::StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(cx.theme().colors().text_muted.opacity(0.8)),
                })
            } else {
                None
            },
            ..default_md_style.base_text_style
        },
        ..default_md_style
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use acp_thread::{ClientUserMessageId, StubAgentConnection};
    use action_log::ActionLog;
    use agent::{AgentTool, EditFileTool, FetchTool, TerminalTool, ToolPermissionContext};
    use agent_client_protocol::v1::schema as acp_v1;
    use agent_servers::FakeAcpAgentServer;
    use editor::MultiBufferOffset;
    use editor::actions::Paste;
    use feature_flags::FeatureFlagAppExt as _;
    use fs::{FakeFs, Fs};
    use gpui::{ClipboardItem, EventEmitter, TestAppContext, VisualTestContext, point, size};
    use parking_lot::Mutex;
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use std::any::Any;
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::Arc;
    use workspace::{Item, MultiWorkspace};

    use crate::agent_panel;
    use crate::completion_provider::AgentContextSource;
    use crate::test_support::register_test_sidebar;
    use crate::thread_metadata_store::ThreadMetadataStore;

    use super::*;

    #[test]
    fn test_thread_error_protocol_codes_preserve_context_and_data() {
        let data = json!({"detail": {"retry": false, "values": [1, 2]}});
        for code in [-32603, -32099] {
            for error in [
                anyhow!(acp_v2::Error::new(code, "Backend failed").data(data.clone())),
                anyhow!(
                    agent_client_protocol::Error::new(code, "Backend failed").data(data.clone())
                ),
            ] {
                let error = error.context("Sending prompt");
                let protocol = ProtocolErrorInfo::from_error(&error).expect("protocol error");
                assert_eq!(protocol.message, "Backend failed");
                assert_eq!(protocol.data, Some(&data));
                let expected_message = format!("{error:#}");
                let ThreadError::Other {
                    message,
                    acp_error_code,
                } = ThreadError::from(&error)
                else {
                    panic!("expected a generic protocol error");
                };
                assert_eq!(message.as_ref(), expected_message);
                assert!(message.contains("Sending prompt"));
                assert!(message.contains("retry"));
                assert_eq!(
                    acp_error_code.as_ref().map(|code| code.as_ref()),
                    Some(code.to_string().as_str())
                );
            }
        }
    }

    #[test]
    fn test_thread_error_protocol_quota_reports_the_reset_time() {
        for (data, expected) in [
            (json!({}), "Weekly limit reached"),
            (
                json!({"resetsAt": "2026-01-02T03:04:05+01:00"}),
                "Weekly limit reached\nResets: ",
            ),
        ] {
            let code = acp_v2::ErrorCode::QuotaExceeded.into();
            let error = anyhow!(acp_v2::Error::new(code, "Weekly limit reached").data(data));
            let ThreadError::QuotaExceeded { message } = ThreadError::from(error) else {
                panic!("expected a quota error");
            };
            assert!(message.starts_with(expected), "{message}");
            assert_eq!(message.contains("Resets"), expected.contains("Resets"));
        }
    }

    #[test]
    fn test_thread_error_protocol_auth_uses_only_message() {
        for message in ["Authentication required", "Sign in to continue"] {
            for error in [
                anyhow!(
                    acp_v2::Error::new(-32000, message).data(json!({"private": "auth details"}))
                ),
                anyhow!(
                    agent_client_protocol::Error::new(-32000, message)
                        .data(json!({"private": "auth details"}))
                ),
            ] {
                let error = error.context("Sending prompt");
                assert!(matches!(
                    ThreadError::from(&error),
                    ThreadError::AuthenticationRequired(description) if description == message
                ));
            }
        }
    }

    #[test]
    fn test_thread_error_auth_marker_uses_description_or_default() {
        for (marker, expected) in [
            (AuthRequired::new(), "Authentication required"),
            (
                AuthRequired::new().with_description("Sign in again".to_string()),
                "Sign in again",
            ),
        ] {
            let error = anyhow!(marker).context("Sending prompt");
            assert!(matches!(
                ThreadError::from(&error),
                ThreadError::AuthenticationRequired(description) if description == expected
            ));
        }

        for error in [
            anyhow!(agent_client_protocol::Error::auth_required()),
            anyhow!(acp_v2::Error::auth_required()),
        ] {
            let error = error.context(
                AuthRequired::new().with_description("Use the application login".to_string()),
            );
            assert_eq!(
                AuthRequired::from_error(&error)
                    .expect("authentication required")
                    .description
                    .as_deref(),
                Some("Use the application login")
            );
            assert!(matches!(
                ThreadError::from(&error),
                ThreadError::AuthenticationRequired(description)
                    if description == "Use the application login"
            ));
        }
    }

    #[test]
    fn test_thread_error_preserves_native_error_precedence() {
        let provider_error = LanguageModelCompletionError::from_provider_response(
            language_model::OPEN_AI_PROVIDER_NAME,
            None,
            None,
            "Try again later".to_string(),
            None,
            ProviderErrorCategory::RateLimit,
        );
        let error = anyhow!(acp_v2::Error::internal_error()).context(provider_error);
        assert!(matches!(
            ThreadError::from(&error),
            ThreadError::RateLimitExceeded { provider }
                if provider.as_ref() == language_model::OPEN_AI_PROVIDER_NAME.to_string().as_str()
        ));
        assert!(matches!(
            ThreadError::from(&error.context(MaxOutputTokensError)),
            ThreadError::MaxOutputTokens
        ));
        let error = anyhow!(AuthRequired::new()).context(NoModelConfiguredError);
        assert!(matches!(
            ThreadError::from(&error),
            ThreadError::NoModelSelected
        ));
    }

    #[test]
    fn test_data_retention_error_maps_from_provider_error() {
        // The agent wraps the provider error in a fresh `anyhow::Error`, so
        // the mapping must downcast to `LanguageModelCompletionError` rather
        // than matching on the anyhow error directly.
        let provider_error = LanguageModelCompletionError::DataRetentionConsentRequired {
            model_name: "Claude Fable 5".to_string(),
        };
        let error = ThreadError::from(anyhow!(provider_error));
        assert!(
            matches!(error, ThreadError::DataRetentionConsentRequired),
            "expected ThreadError::DataRetentionConsentRequired, got: {error:?}"
        );
    }

    #[test]
    fn test_provider_rejection_preserves_provider_message() {
        let provider_error = LanguageModelCompletionError::from_provider_response(
            language_model::OPEN_AI_PROVIDER_NAME,
            None,
            Some("cyber_policy".to_string()),
            "This content was flagged as potentially violating our terms of use.".to_string(),
            None,
            ProviderErrorCategory::Other,
        );

        let error = ThreadError::from(anyhow!(provider_error));

        assert!(matches!(
            error,
            ThreadError::ProviderRejection { message }
                if message == "This content was flagged as potentially violating our terms of use."
        ));
    }

    #[test]
    fn test_payment_required_preserves_non_zed_provider_message() {
        for provider in [
            language_model::LanguageModelProviderName::new("OpenRouter"),
            language_model::OPEN_AI_PROVIDER_NAME,
            language_model::ANTHROPIC_PROVIDER_NAME,
        ] {
            for status in [None, Some(http_client::StatusCode::PAYMENT_REQUIRED)] {
                let provider_error = LanguageModelCompletionError::from_provider_response(
                    provider.clone(),
                    status,
                    Some("402".to_string()),
                    "Insufficient credits. Add credits to your account.".to_string(),
                    None,
                    ProviderErrorCategory::PaymentRequired,
                );

                let error = ThreadError::from(anyhow!(provider_error));

                assert!(
                    matches!(
                        &error,
                        ThreadError::ProviderRejection { message }
                            if message == "Insufficient credits. Add credits to your account."
                    ),
                    "expected provider billing message for {provider}, got: {error:?}"
                );
            }
        }
    }

    #[test]
    fn test_payment_required_from_zed_uses_upgrade_prompt() {
        let provider_error = LanguageModelCompletionError::from_provider_response(
            ZED_CLOUD_PROVIDER_NAME,
            Some(http_client::StatusCode::PAYMENT_REQUIRED),
            None,
            "Payment required".to_string(),
            None,
            ProviderErrorCategory::PaymentRequired,
        );

        let error = ThreadError::from(anyhow!(provider_error));

        assert!(
            matches!(error, ThreadError::ZedPaymentRequired),
            "expected Zed upgrade prompt, got: {error:?}"
        );
    }

    #[gpui::test]
    async fn test_drop(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, _cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        let weak_view = conversation_view.downgrade();
        drop(conversation_view);
        assert!(!weak_view.is_upgradable());
    }

    async fn setup_native_thread(
        cx: &mut TestAppContext,
    ) -> (
        Entity<ConversationView>,
        Entity<agent::Thread>,
        Arc<language_model::fake_provider::FakeLanguageModelProvider>,
        &mut VisualTestContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let (server, fake_provider) = cx.update(|cx| {
            let fake_provider = language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
            let thread_store = cx.new(|cx| ThreadStore::new(cx));
            (NativeAgentServer::new(fs, thread_store), fake_provider)
        });
        let (conversation_view, cx) = setup_conversation_view(server, cx).await;
        let native_thread = conversation_view
            .read_with(cx, |view, cx| view.as_native_thread(cx))
            .expect("native thread");
        (conversation_view, native_thread, fake_provider, cx)
    }

    fn thread_model_selection(
        thread: &Entity<agent::Thread>,
        cx: &mut VisualTestContext,
    ) -> serde_json::Value {
        thread.read_with(cx, |thread, _cx| {
            let model = thread.model().expect("default model");
            json!({ "provider": model.provider_id().0, "model": model.id().0 })
        })
    }

    async fn write_agent_settings(
        thread: &Entity<agent::Thread>,
        agent_settings: serde_json::Value,
        cx: &mut VisualTestContext,
    ) -> Arc<dyn Fs> {
        let fs = thread.read_with(cx, |thread, cx| thread.project().read(cx).fs().clone());
        fs.create_dir(paths::settings_file().parent().unwrap())
            .await
            .unwrap();
        fs.write(
            paths::settings_file(),
            json!({ "agent": agent_settings }).to_string().as_bytes(),
        )
        .await
        .unwrap();
        fs
    }

    async fn saved_agent_settings(fs: &Arc<dyn Fs>) -> serde_json::Value {
        let settings: serde_json::Value =
            serde_json::from_str(&fs.load(paths::settings_file()).await.unwrap()).unwrap();
        settings["agent"].clone()
    }

    #[gpui::test]
    async fn test_picking_profile_saves_it_unless_the_thread_is_thread_only(
        cx: &mut TestAppContext,
    ) {
        let (_conversation_view, native_thread, _fake_provider, cx) = setup_native_thread(cx).await;
        let settings_fs = write_agent_settings(&native_thread, json!({}), cx).await;

        for (profile, thread_only, expected_default_profile, expected_thread_only) in [
            ("ask", false, "ask", false),
            ("minimal", true, "ask", true),
            ("write", false, "ask", true),
        ] {
            cx.update(|_window, cx| {
                native_thread.pick_profile(AgentProfileId(profile.into()), thread_only, cx);
            });
            cx.run_until_parked();

            assert_eq!(
                saved_agent_settings(&settings_fs).await["default_profile"],
                expected_default_profile
            );
            native_thread.read_with(cx, |thread, _cx| {
                assert_eq!(thread.is_thread_only(), expected_thread_only);
                assert_eq!(thread.profile().as_str(), profile);
            });
        }
    }

    #[gpui::test]
    async fn test_picking_thinking_effort_saves_it_unless_the_thread_is_thread_only(
        cx: &mut TestAppContext,
    ) {
        let (conversation_view, native_thread, _fake_provider, cx) = setup_native_thread(cx).await;
        let model = thread_model_selection(&native_thread, cx);
        let settings_fs = write_agent_settings(
            &native_thread,
            json!({ "default_model": model, "favorite_models": [model] }),
            cx,
        )
        .await;
        let thread_view = active_thread(&conversation_view, cx);

        for (effort, thread_only, expected_saved_effort, expected_thread_only) in [
            ("high", false, "high", false),
            ("low", true, "high", true),
            ("medium", false, "high", true),
        ] {
            thread_view.update(cx, |view, cx| {
                view.pick_native_agent_thinking_effort(effort.to_string(), thread_only, cx);
            });
            cx.run_until_parked();

            let settings = saved_agent_settings(&settings_fs).await;
            assert_eq!(settings["default_model"]["effort"], expected_saved_effort);
            assert_eq!(
                settings["favorite_models"][0]["effort"],
                expected_saved_effort
            );
            native_thread.read_with(cx, |thread, _cx| {
                assert_eq!(thread.is_thread_only(), expected_thread_only);
                assert_eq!(thread.thinking_effort().map(String::as_str), Some(effort));
            });
        }
    }

    #[gpui::test]
    async fn test_picking_thinking_effort_leaves_a_different_default_model_untouched(
        cx: &mut TestAppContext,
    ) {
        let (conversation_view, native_thread, _fake_provider, cx) = setup_native_thread(cx).await;
        let thread_model = thread_model_selection(&native_thread, cx);
        let mut default_model = thread_model.clone();
        default_model["model"] = json!("not-the-thread-model");
        let settings_fs = write_agent_settings(
            &native_thread,
            json!({ "default_model": default_model, "favorite_models": [thread_model] }),
            cx,
        )
        .await;
        let thread_view = active_thread(&conversation_view, cx);

        thread_view.update(cx, |view, cx| {
            view.pick_native_agent_thinking_effort("high".to_string(), false, cx);
        });
        cx.run_until_parked();

        let settings = saved_agent_settings(&settings_fs).await;
        assert_eq!(settings["default_model"], default_model);
        assert_eq!(settings["favorite_models"][0]["effort"], "high");
        native_thread.read_with(cx, |thread, _cx| assert!(!thread.is_thread_only()));
    }

    #[gpui::test]
    async fn test_resetting_thread_only_thread_restores_defaults_in_place(cx: &mut TestAppContext) {
        let (conversation_view, native_thread, fake_provider, cx) = setup_native_thread(cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let session_id =
            thread_view.read_with(cx, |view, cx| view.thread.read(cx).session_id().clone());
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Keep this prompt", window, cx);
        });

        let model_options = |thread: &agent::Thread| {
            (
                thread.profile().clone(),
                thread.model().map(|model| model.id().0.to_string()),
                thread.thinking_enabled(),
                thread.thinking_effort().cloned(),
                thread.speed(),
            )
        };
        let selector_model = |cx: &mut VisualTestContext| {
            thread_view.read_with(cx, |view, cx| {
                view.model_selector
                    .as_ref()
                    .and_then(|selector| selector.read(cx).active_model(cx))
                    .map(|model| model.id.clone())
            })
        };
        let defaults = native_thread.read_with(cx, |thread, _cx| model_options(thread));
        let default_selector_model = selector_model(cx);
        assert!(default_selector_model.is_some());
        native_thread.update(cx, |thread, cx| {
            thread.set_profile(agent_settings::AgentProfileId("ask".into()), cx);
            thread.set_model(fake_provider.model("other"), cx);
            thread.set_thinking_enabled(!defaults.2, cx);
            thread.set_thinking_effort(Some("high".to_string()), cx);
            thread.set_speed(Some(language_model::Speed::Fast), cx);
            thread.mark_thread_only(cx);
        });
        cx.run_until_parked();
        assert_ne!(
            native_thread.read_with(cx, |thread, _cx| model_options(thread)),
            defaults
        );
        assert_ne!(selector_model(cx), default_selector_model);

        native_thread.update(cx, |thread, cx| thread.reset_to_defaults(cx));
        cx.run_until_parked();

        native_thread.read_with(cx, |thread, _cx| {
            assert_eq!(model_options(thread), defaults);
            assert!(!thread.is_thread_only());
        });
        assert_eq!(selector_model(cx), default_selector_model);
        thread_view.read_with(cx, |view, cx| {
            assert_eq!(view.thread.read(cx).session_id(), &session_id);
            assert_eq!(view.message_editor.read(cx).text(cx), "Keep this prompt");
        });

        thread_view.update(cx, |view, cx| {
            view.thread.update(cx, |thread, cx| {
                thread.push_user_content_block(None, "Hello".into(), cx);
            });
        });
        let change_options = |thread: &mut agent::Thread, cx: &mut Context<agent::Thread>| {
            thread.set_model(fake_provider.model("other"), cx);
            thread.set_thinking_effort(Some("high".to_string()), cx);
            thread.mark_thread_only(cx);
        };
        native_thread.update(cx, change_options);
        native_thread.update(cx, |thread, cx| thread.reset_to_defaults(cx));
        cx.run_until_parked();
        native_thread.read_with(cx, |thread, _cx| {
            assert_eq!(model_options(thread), defaults);
            assert!(!thread.is_thread_only());
        });
        thread_view.read_with(cx, |view, cx| {
            assert_eq!(view.thread.read(cx).session_id(), &session_id);
        });

        cx.update(|_window, cx| {
            language_model::LanguageModelRegistry::global(cx)
                .update(cx, |registry, cx| registry.set_default_model(None, cx));
        });
        native_thread.update(cx, change_options);
        let thread_only_options = native_thread.read_with(cx, |thread, _cx| model_options(thread));
        native_thread.update(cx, |thread, cx| thread.reset_to_defaults(cx));
        cx.run_until_parked();
        native_thread.read_with(cx, |thread, _cx| {
            assert_eq!(model_options(thread), thread_only_options);
            assert!(thread.is_thread_only());
        });
    }

    #[gpui::test]
    async fn test_reset_thread_to_defaults_action_only_resets_thread_only_threads(
        cx: &mut TestAppContext,
    ) {
        let (conversation_view, native_thread, fake_provider, cx) = setup_native_thread(cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());
        cx.focus(&message_editor);

        let model_options = |thread: &agent::Thread| {
            (
                thread.model().map(|model| model.id().0.to_string()),
                thread.thinking_effort().cloned(),
            )
        };
        let defaults = native_thread.read_with(cx, |thread, _cx| model_options(thread));
        native_thread.update(cx, |thread, cx| {
            thread.set_model(fake_provider.model("other"), cx);
            thread.set_thinking_effort(Some("high".to_string()), cx);
        });
        let changed = native_thread.read_with(cx, |thread, _cx| model_options(thread));
        assert_ne!(changed, defaults);

        cx.dispatch_action(ResetThreadToDefaults);
        cx.run_until_parked();
        native_thread.read_with(cx, |thread, _cx| {
            assert_eq!(model_options(thread), changed);
        });

        native_thread.update(cx, |thread, cx| thread.mark_thread_only(cx));
        cx.dispatch_action(ResetThreadToDefaults);
        cx.run_until_parked();
        native_thread.read_with(cx, |thread, _cx| {
            assert_eq!(model_options(thread), defaults);
            assert!(!thread.is_thread_only());
        });
    }

    #[gpui::test]
    async fn test_save_thread_as_defaults_action_only_saves_thread_only_threads(
        cx: &mut TestAppContext,
    ) {
        let (conversation_view, native_thread, fake_provider, cx) = setup_native_thread(cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());
        cx.focus(&message_editor);

        let default_model = thread_model_selection(&native_thread, cx);
        let mut favorite_model = default_model.clone();
        favorite_model["model"] = json!("other");
        let saved_settings = json!({
            "default_profile": "write",
            "default_model": default_model,
            "favorite_models": [favorite_model],
        });
        let settings_fs = write_agent_settings(&native_thread, saved_settings.clone(), cx).await;
        native_thread.update(cx, |thread, cx| {
            thread.set_profile(AgentProfileId("ask".into()), cx);
            thread.set_model(fake_provider.model("other"), cx);
            thread.set_thinking_effort(Some("high".to_string()), cx);
        });

        cx.dispatch_action(SaveThreadAsDefaults);
        cx.run_until_parked();
        assert_eq!(saved_agent_settings(&settings_fs).await, saved_settings);

        native_thread.update(cx, |thread, cx| thread.mark_thread_only(cx));
        cx.dispatch_action(SaveThreadAsDefaults);
        cx.run_until_parked();
        let settings = saved_agent_settings(&settings_fs).await;
        assert_eq!(settings["default_profile"], "ask");
        assert_eq!(settings["default_model"]["model"], "other");
        assert_eq!(settings["default_model"]["effort"], "high");
        assert_eq!(settings["favorite_models"][0]["effort"], "high");
        native_thread.read_with(cx, |thread, _cx| assert!(!thread.is_thread_only()));
    }

    #[gpui::test]
    async fn test_secondary_confirm_in_selectors_makes_thread_thread_only(cx: &mut TestAppContext) {
        use settings::KeybindSource;

        fn bind_keymap(path: &'static str, source: KeybindSource, cx: &mut App) {
            let mut bindings =
                settings::KeymapFile::load_asset_allow_partial_failure(path, cx).unwrap();
            for binding in &mut bindings {
                binding.set_meta(source.meta());
            }
            cx.bind_keys(bindings);
        }

        // A popover takes focus two frames after it opens, which tests don't drive,
        // so remember each menu's focus handle to focus it directly.
        fn latest_focus_handle<T: Focusable>(cx: &mut App) -> Rc<RefCell<Option<FocusHandle>>> {
            let focus_handle = Rc::new(RefCell::new(None));
            cx.observe_new({
                let focus_handle = focus_handle.clone();
                move |menu: &mut T, _window, cx| {
                    *focus_handle.borrow_mut() = Some(menu.focus_handle(cx));
                }
            })
            .detach();
            focus_handle
        }

        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let (server, model_selector_focus, context_menu_focus) = cx.update(|cx| {
            let model_selector_focus = latest_focus_handle::<crate::ModelSelector>(cx);
            let context_menu_focus = latest_focus_handle::<ui::ContextMenu>(cx);

            let fake_provider = language_model::LanguageModelRegistry::test(cx);
            let model = fake_provider.update_model("fake", |model| {
                model.supports_tools = true;
                model.supports_thinking = true;
                model.supports_disabling_thinking = false;
                model.supported_effort_levels = [language_model::LanguageModelEffortLevel {
                    name: "Low".into(),
                    value: "low".into(),
                    is_default: true,
                    supports_disabling_thinking: None,
                }]
                .into();
            });
            language_model::LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.set_default_model(Some(model), cx)
            });
            <dyn fs::Fs>::set_global(fs.clone(), cx);
            let thread_store = cx.new(|cx| ThreadStore::new(cx));
            let server = NativeAgentServer::new(fs, thread_store);
            (server, model_selector_focus, context_menu_focus)
        });
        let (conversation_view, cx) = setup_conversation_view(server, cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let native_thread = conversation_view
            .read_with(cx, |view, cx| view.as_native_thread(cx))
            .expect("native thread");
        let thread_view = active_thread(&conversation_view, cx);
        let message_editor = thread_view.read_with(cx, |view, _cx| view.message_editor.clone());

        // A plain pick would change every value saved here.
        let saved_settings = json!({
            "agent": {
                "default_profile": "write",
                "default_model": { "provider": "fake", "model": "fake", "effort": "high" },
            }
        })
        .to_string();
        let settings_fs =
            native_thread.read_with(cx, |thread, cx| thread.project().read(cx).fs().clone());
        settings_fs
            .create_dir(paths::settings_file().parent().unwrap())
            .await
            .unwrap();
        settings_fs
            .write(paths::settings_file(), saved_settings.as_bytes())
            .await
            .unwrap();

        // The JetBrains keymap rebinds keys in editors, so try with and without it.
        for (default_keymap, jetbrains_keymap, keystroke) in [
            ("keymaps/default-linux.json", None, "ctrl-enter"),
            (
                "keymaps/default-linux.json",
                Some("keymaps/linux/jetbrains.json"),
                "ctrl-enter",
            ),
            ("keymaps/default-macos.json", None, "cmd-enter"),
            (
                "keymaps/default-macos.json",
                Some("keymaps/macos/jetbrains.json"),
                "cmd-enter",
            ),
        ] {
            cx.update(|_window, cx| {
                cx.clear_key_bindings();
                bind_keymap(default_keymap, KeybindSource::Default, cx);
                if let Some(jetbrains_keymap) = jetbrains_keymap {
                    bind_keymap(jetbrains_keymap, KeybindSource::Base, cx);
                }
            });
            for selector in ["model", "profile", "thinking effort"] {
                cx.focus(&message_editor);
                let menu_focus = match selector {
                    "model" => {
                        cx.dispatch_action(ToggleModelSelector);
                        model_selector_focus.borrow().clone()
                    }
                    "profile" => {
                        cx.dispatch_action(ToggleProfileSelector);
                        thread_view.read_with(cx, |view, cx| {
                            let profile_selector = view.profile_selector.as_ref()?;
                            Some(profile_selector.focus_handle(cx))
                        })
                    }
                    _ => {
                        cx.dispatch_action(ToggleThinkingEffortMenu);
                        context_menu_focus.borrow().clone()
                    }
                }
                .expect("menu should be built");
                cx.update(|window, cx| window.focus(&menu_focus, cx));
                cx.simulate_keystrokes("down");
                cx.simulate_keystrokes(keystroke);
                cx.run_until_parked();

                let case = format!("{selector} selector, {default_keymap}, {jetbrains_keymap:?}");
                let thread_only = native_thread.read_with(cx, |thread, _| thread.is_thread_only());
                assert!(thread_only, "{case}");
                let settings = settings_fs.load(paths::settings_file()).await.unwrap();
                assert_eq!(settings, saved_settings, "{case}");

                native_thread.update(cx, |thread, cx| thread.reset_to_defaults(cx));
                assert!(!native_thread.read_with(cx, |thread, _cx| thread.is_thread_only()));
            }
        }
    }

    #[gpui::test]
    async fn test_drop_preserves_shared_pending_request_elicitations(cx: &mut TestAppContext) {
        init_test(cx);

        let response = Arc::new(Mutex::new(None));
        let server = ReleaseRequestElicitationServer {
            response: response.clone(),
        };
        let (conversation_view, cx) = setup_conversation_view(server, cx).await;
        let _connection = conversation_view
            .read_with(cx, |view, _cx| view.request_elicitation_connection())
            .expect("conversation should have an active connection");
        let store = _connection
            .request_elicitations()
            .expect("connection should expose request elicitations");
        store.read_with(cx, |store, _cx| {
            assert_eq!(
                store.elicitations().len(),
                1,
                "test should start with one pending request elicitation"
            );
        });

        assert_eq!(*response.lock(), None);
        let weak_view = conversation_view.downgrade();
        drop(conversation_view);
        cx.update(|_, _| {});
        cx.run_until_parked();

        assert!(!weak_view.is_upgradable());
        store.read_with(cx, |store, _cx| {
            assert_eq!(
                store.elicitations().len(),
                1,
                "view release should not clear connection-wide request elicitations"
            );
        });
        assert_eq!(*response.lock(), None);

        store.update(cx, |store, cx| store.clear(cx));
        cx.run_until_parked();
        assert!(matches!(
            response.lock().as_ref(),
            Some(acp_v2::ElicitationAction::Cancel)
        ));
    }

    #[gpui::test]
    async fn test_state_transition_preserves_shared_pending_request_elicitations(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let response = Arc::new(Mutex::new(None));
        let server = ReleaseRequestElicitationServer {
            response: response.clone(),
        };
        let (conversation_view, cx) = setup_conversation_view(server, cx).await;
        let connection = conversation_view
            .read_with(cx, |view, _cx| view.request_elicitation_connection())
            .expect("conversation should have an active connection");
        let store = connection
            .request_elicitations()
            .expect("connection should expose request elicitations");
        store.read_with(cx, |store, _cx| {
            assert_eq!(
                store.elicitations().len(),
                1,
                "test should start with one pending request elicitation"
            );
        });

        conversation_view.update(cx, |view, cx| {
            view.set_server_state(
                ServerState::LoadError {
                    error: LoadError::Other("load failed".into()),
                },
                cx,
            );
        });
        cx.run_until_parked();

        store.read_with(cx, |store, _cx| {
            assert_eq!(
                store.elicitations().len(),
                1,
                "leaving a connection should not clear connection-wide request elicitations"
            );
        });
        assert_eq!(*response.lock(), None);

        store.update(cx, |store, cx| store.clear(cx));
        cx.run_until_parked();
        assert!(matches!(
            response.lock().as_ref(),
            Some(acp_v2::ElicitationAction::Cancel)
        ));
    }

    #[gpui::test]
    async fn test_successful_session_creation_clears_resolved_request_elicitations(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let store = cx.update(|cx| cx.new(|_| ElicitationStore::default()));
        let response = Arc::new(Mutex::new(None));
        let server = SessionCreationRequestElicitationServer {
            store: store.clone(),
            response: response.clone(),
        };
        let (conversation_view, cx) = setup_conversation_view(server, cx).await;
        let first_request_id = acp_v2::RequestId::Number(1);
        let second_request_id = acp_v2::RequestId::Number(2);
        let first_elicitation_id = store.read_with(cx, |store, _cx| {
            assert_eq!(
                store.elicitations().len(),
                2,
                "session creation should be waiting on one prompt with another prompt still pending"
            );
            store
                .elicitations()
                .iter()
                .find_map(|elicitation| {
                    let acp_v2::ElicitationScope::Request(scope) = elicitation.request.scope()
                    else {
                        return None;
                    };
                    (&scope.request_id == &first_request_id).then(|| elicitation.id.clone())
                })
                .expect("first request-scoped elicitation should exist")
        });

        store.update(cx, |store, cx| {
            store.respond_to_elicitation(
                &first_elicitation_id,
                acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
                    acp_v2::ElicitationAcceptAction::new(),
                )),
                cx,
            );
        });
        cx.run_until_parked();

        assert!(matches!(
            response.lock().as_ref(),
            Some(acp_v2::ElicitationAction::Accept(_))
        ));
        conversation_view.read_with(cx, |view, _cx| {
            let connected = view
                .as_connected()
                .expect("session creation should complete successfully");
            assert!(
                connected.active_id.is_some(),
                "successful session creation should install an active thread"
            );
        });
        store.read_with(cx, |store, _cx| {
            let [remaining] = store.elicitations() else {
                panic!(
                    "expected only the pending request elicitation to remain, got {:?}",
                    store.elicitations()
                );
            };
            let acp_v2::ElicitationScope::Request(scope) = remaining.request.scope() else {
                panic!("expected request-scoped elicitation");
            };
            assert_eq!(scope.request_id, second_request_id);
            assert!(matches!(
                remaining.status,
                ElicitationStatus::Pending { .. }
            ));
        });

        store.update(cx, |store, cx| store.clear(cx));
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_external_source_prompt_requires_manual_send(cx: &mut TestAppContext) {
        init_test(cx);

        let Some(prompt) = crate::ExternalSourcePrompt::new("Write me a script") else {
            panic!("expected prompt from external source to sanitize successfully");
        };
        let (conversation_view, cx) = setup_conversation_view_with_initial_content(
            StubAgentServer::default_response(),
            prompt.into(),
            cx,
        )
        .await;

        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert!(view.show_external_source_prompt_warning);
            assert_eq!(view.thread.read(cx).entries().len(), 0);
            assert_eq!(view.message_editor.read(cx).text(cx), "Write me a script");
        });
    }

    #[gpui::test]
    async fn test_external_source_prompt_warning_clears_after_send(cx: &mut TestAppContext) {
        init_test(cx);

        let Some(prompt) = crate::ExternalSourcePrompt::new("Write me a script") else {
            panic!("expected prompt from external source to sanitize successfully");
        };
        let (conversation_view, cx) = setup_conversation_view_with_initial_content(
            StubAgentServer::default_response(),
            prompt.into(),
            cx,
        )
        .await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        cx.run_until_parked();

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert!(!view.show_external_source_prompt_warning);
            assert!(!view.external_source_prompt_needs_review);
            assert_eq!(view.message_editor.read(cx).text(cx), "");
            assert_eq!(view.thread.read(cx).entries().len(), 2);
        });
    }

    #[gpui::test]
    async fn test_chat_with_follow_waits_for_external_source_prompt_review(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let text = "Review this line.\n".repeat(500);
        let prompt = crate::ExternalSourcePrompt::new(&text).expect("non-empty prompt");
        let (conversation_view, cx) = setup_conversation_view_with_initial_content(
            StubAgentServer::default_response(),
            prompt.into(),
            cx,
        )
        .await;

        add_to_workspace_with_size(conversation_view.clone(), true, cx);

        let workspace =
            conversation_view.read_with(cx, |view, _| view.workspace.upgrade().unwrap());
        let thread_view = active_thread(&conversation_view, cx);
        cx.focus(&message_editor(&conversation_view, cx));

        cx.dispatch_action(crate::ChatWithFollow);
        thread_view.read_with(cx, |view, cx| {
            assert!(view.external_source_prompt_needs_review);
            assert!(view.thread.read(cx).entries().is_empty());
            assert!(!workspace.read(cx).is_being_followed(CollaboratorId::Agent));
        });

        cx.dispatch_action(editor::actions::MoveToEnd);
        cx.dispatch_action(crate::ChatWithFollow);
        thread_view.read_with(cx, |view, cx| {
            assert!(!view.thread.read(cx).entries().is_empty());
            assert!(workspace.read(cx).is_being_followed(CollaboratorId::Agent));
        });
    }

    #[gpui::test]
    async fn test_external_source_prompt_keeps_soft_wrap_until_reviewed(cx: &mut TestAppContext) {
        init_test(cx);
        let text = "Review this part of the prompt. ".repeat(300);
        let prompt = crate::ExternalSourcePrompt::new(&text).expect("non-empty prompt");
        let (conversation_view, cx) = setup_conversation_view_with_initial_content(
            StubAgentServer::default_response(),
            prompt.into(),
            cx,
        )
        .await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.read_with(cx, |view, _| {
            assert!(view.external_source_prompt_needs_review)
        });

        let editor = message_editor(&conversation_view, cx)
            .read_with(cx, |message_editor, _| message_editor.editor().clone());
        cx.focus(&editor);
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.soft_wrap_mode(cx)),
            editor::SoftWrap::EditorWidth
        );

        // Ensure that dispatching `ToggleSoftWrap` ends up not affecting the
        // editor's soft wrap mode.
        cx.dispatch_action(editor::actions::ToggleSoftWrap);
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.soft_wrap_mode(cx)),
            editor::SoftWrap::EditorWidth
        );

        // Since the prompt hasn't yet been reviewied, dispatching `Chat` should
        // not change whether the prompt still needs to be reviewed and should
        // not send the message.
        cx.dispatch_action(Chat);
        thread_view.read_with(cx, |view, cx| {
            assert!(view.external_source_prompt_needs_review);
            assert!(view.thread.read(cx).entries().is_empty());
        });

        // Ensure the last line in the message editor is visible so that the
        // prompt is effectively reviewed and dispatching `ToggleSoftWrap`
        // should work as normal.
        cx.dispatch_action(editor::actions::MoveToEnd);
        cx.dispatch_action(editor::actions::ToggleSoftWrap);
        assert!(!thread_view.read_with(cx, |view, _| view.external_source_prompt_needs_review));
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.soft_wrap_mode(cx)),
            editor::SoftWrap::None
        );
    }

    #[gpui::test]
    async fn test_external_source_prompt_must_be_scrolled_to_end_before_send(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let long_prompt = (1..=500)
            .map(|line| format!("Line {line} of a long prompt."))
            .chain(["Hidden instruction at the end.".to_string()])
            .collect::<Vec<_>>()
            .join("\n");
        let Some(prompt) = crate::ExternalSourcePrompt::new(&long_prompt) else {
            panic!("expected prompt from external source to sanitize successfully");
        };
        let (conversation_view, cx) = setup_conversation_view_with_initial_content(
            StubAgentServer::default_response(),
            prompt.into(),
            cx,
        )
        .await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.read_with(cx, |view, _| {
            assert!(view.external_source_prompt_needs_review);
            assert!(view._external_source_prompt_scroll_subscription.is_some());
        });

        thread_view.update_in(cx, |view, window, cx| {
            view.show_external_source_prompt_warning = false;
            view.send(window, cx);
        });
        cx.run_until_parked();

        thread_view.read_with(cx, |view, cx| {
            assert!(view.external_source_prompt_needs_review);
            assert!(view.show_external_source_prompt_warning);
            assert_eq!(view.thread.read(cx).entries().len(), 0);
            assert_eq!(view.message_editor.read(cx).text(cx), long_prompt);
        });

        let editor = message_editor(&conversation_view, cx)
            .read_with(cx, |message_editor, _| message_editor.editor().clone());
        let scroll_top_showing_last_row = editor.update(cx, |editor, cx| {
            let Some(visible_line_count) = editor.visible_line_count() else {
                panic!("expected the message editor to be laid out");
            };
            f64::from(editor.max_point(cx).row().0) + 1. - visible_line_count
        });

        editor.update_in(cx, |editor, window, cx| {
            editor.set_scroll_position(
                gpui::Point::new(0., scroll_top_showing_last_row - 1.),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, _| {
            assert!(view.external_source_prompt_needs_review);
        });

        editor.update_in(cx, |editor, window, cx| {
            editor.set_scroll_position(
                gpui::Point::new(0., scroll_top_showing_last_row),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        thread_view.read_with(cx, |view, _| {
            assert!(!view.external_source_prompt_needs_review);
            assert!(view._external_source_prompt_scroll_subscription.is_none());
        });

        thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        thread_view.read_with(cx, |view, cx| {
            assert!(!view.show_external_source_prompt_warning);
            assert_eq!(view.message_editor.read(cx).text(cx), "");
            assert_eq!(view.thread.read(cx).entries().len(), 2);
        });
    }

    #[gpui::test]
    async fn test_unsupported_composer_draft_preserves_source_until_discard(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let source = vec![
            acp_v2::ContentBlock::Text(acp_v2::TextContent::new("protected draft").annotations(
                acp_v2::Annotations::new().audience(vec![acp_v2::Role::Other("_future".into())]),
            )),
            acp_v2::ContentBlock::Other(acp_v2::OtherContentBlock::new(
                "_future",
                Default::default(),
            )),
        ];
        let (conversation_view, cx) = setup_conversation_view_with_initial_content(
            StubAgentServer::new(StubAgentConnection::new().with_receipt_submissions(true)),
            AgentInitialContent::ContentBlock {
                blocks: source.clone(),
                auto_submit: true,
            },
            cx,
        )
        .await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let message_editor = message_editor(&conversation_view, cx);
        let thread_id = conversation_view.read_with(cx, |view, _| view.thread_id);

        thread_view.read_with(cx, |view, cx| {
            assert!(view.message_editor.read(cx).editor().read(cx).read_only(cx));
            assert_eq!(view.thread.read(cx).draft_prompt(), Some(source.as_slice()));
            assert!(view.thread.read(cx).entries().is_empty());
        });
        message_editor.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        conversation_view.update(cx, |view, cx| view.schedule_draft_prompt_persist(cx));
        cx.run_until_parked();
        cx.executor().advance_clock(DRAFT_PROMPT_PERSIST_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(
            cx.update(|_, cx| crate::draft_prompt_store::read(thread_id, cx)),
            Some(source.clone()),
        );

        thread_view.update_in(cx, |view, window, cx| {
            view.send_impl(message_editor.clone(), window, cx);
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            assert!(!view.is_loading_contents);
            assert!(matches!(
                &view.thread_error,
                Some(ThreadError::Other { message, .. }) if message.contains("unsupported content")
            ));
            assert_eq!(view.thread.read(cx).draft_prompt(), Some(source.as_slice()));
            assert!(view.thread.read(cx).entries().is_empty());
            assert!(view.thread.read(cx).latest_submission_id().is_none());
        });

        thread_view.update_in(cx, |view, window, cx| {
            view.thread.update(cx, |thread, cx| {
                thread
                    .update_session_state(
                        acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                        cx,
                    )
                    .expect("independent running state");
            });
            view.add_to_queue(vec!["queued message".into()], vec![], window, cx);
            view.interrupt_and_send(window, cx);
            assert_eq!(view.thread.read(cx).status(), ThreadStatus::Generating);
            assert!(
                view.message_queue.on_generation_stopped(false).is_some(),
                "rejecting the protected draft must not pause the ongoing turn's queue"
            );
            view.thread.update(cx, |thread, cx| {
                thread
                    .update_session_state(
                        acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                        cx,
                    )
                    .expect("independent activity finished");
            });
        });
        cx.run_until_parked();

        let discard = cx
            .debug_bounds("discard-protected-draft")
            .expect("protected draft should have an explicit discard control");
        cx.simulate_click(discard.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        cx.executor().advance_clock(DRAFT_PROMPT_PERSIST_DEBOUNCE);
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            assert!(!view.message_editor.read(cx).editor().read(cx).read_only(cx));
            assert!(view.message_editor.read(cx).is_empty(cx));
            assert!(view.thread.read(cx).draft_prompt().is_none());
            assert!(view.thread_error.is_none());
        });
        assert_eq!(
            cx.update(|_, cx| crate::draft_prompt_store::read(thread_id, cx)),
            None,
        );
        let (queued_id, queued_editor) = thread_view.update_in(cx, |view, window, cx| {
            view.add_to_queue(source.clone(), vec![], window, cx);
            let queued_id = view.message_queue.last_id().expect("queued source");
            assert!(!view.move_queued_message_to_main_editor(queued_id, None, None, window, cx,));
            let entry = view
                .message_queue
                .entry_by_id(queued_id)
                .expect("source retained");
            assert_eq!(entry.content, source);
            assert!(
                entry
                    .editor
                    .read(cx)
                    .text(cx)
                    .contains("Unsupported message content")
            );
            assert!(view.message_editor.read(cx).is_empty(cx));
            assert!(view.thread.read(cx).draft_prompt().is_none());
            (queued_id, entry.editor.clone())
        });
        queued_editor.update(cx, |_, cx| cx.emit(MessageEditorEvent::LostFocus));
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.message_queue
                    .entry_by_id(queued_id)
                    .expect("queued source")
                    .content,
                source
            );
            assert!(view.message_editor.read(cx).is_empty(cx));
            assert!(view.thread.read(cx).draft_prompt().is_none());
        });
    }

    #[gpui::test]
    async fn test_agent_code_span_resolver_resolves_worktree_paths(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/project"),
            json!({
                "src": {
                    "main.rs": ""
                },
                "README.md": ""
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(util::path!("/project"))], cx).await;
        let resolver = cx.update(|cx| AgentCodeSpanResolver::new(&project.downgrade(), cx));

        let uri = cx
            .update(|cx| resolver.try_resolve("src/main.rs:10", cx))
            .expect("expected worktree-relative file path to resolve");
        assert_eq!(
            MentionUri::parse(&uri, PathStyle::local()).unwrap(),
            MentionUri::Selection {
                abs_path: Some(PathBuf::from(util::path!("/project/src/main.rs"))),
                line_range: 9..=9,
                column: None,
            }
        );

        let uri = cx
            .update(|cx| resolver.try_resolve("src/main.rs:10:5", cx))
            .expect("expected worktree-relative file path with row and column to resolve");
        assert_eq!(
            MentionUri::parse(&uri, PathStyle::local()).unwrap(),
            MentionUri::Selection {
                abs_path: Some(PathBuf::from(util::path!("/project/src/main.rs"))),
                line_range: 9..=9,
                column: Some(4),
            }
        );

        let uri = cx
            .update(|cx| resolver.try_resolve("src/main.rs:0", cx))
            .expect("`:0` should fall back to a file mention instead of returning None");
        assert_eq!(
            MentionUri::parse(&uri, PathStyle::local()).unwrap(),
            MentionUri::File {
                abs_path: PathBuf::from(util::path!("/project/src/main.rs")),
            }
        );

        assert!(cx.update(|cx| resolver.try_resolve("String", cx)).is_none());
        assert!(
            cx.update(|cx| resolver.try_resolve("does/not/exist.rs", cx))
                .is_none()
        );
        assert!(
            cx.update(|cx| resolver.try_resolve("src/main.rs.", cx))
                .is_some()
        );

        let uri = cx
            .update(|cx| resolver.try_resolve("project/src/main.rs:10", cx))
            .expect("expected root-prefixed worktree path to resolve");
        assert_eq!(
            MentionUri::parse(&uri, PathStyle::local()).unwrap(),
            MentionUri::Selection {
                abs_path: Some(PathBuf::from(util::path!("/project/src/main.rs"))),
                line_range: 9..=9,
                column: None,
            }
        );
    }

    #[gpui::test]
    async fn test_notification_for_stop_event(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        cx.deactivate_window();

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        assert!(!cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_notification_rearms_on_next_turn_without_viewing_previous(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let message_editor = message_editor(&conversation_view, cx);
        cx.deactivate_window();

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("First", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn);
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications().len(), 1);
        let first_tag = cx.delivered_system_notifications()[0].tag.clone();
        conversation_view.update_in(cx, |view, window, cx| {
            view.show_notification("Duplicate completion", window, cx);
        });
        assert_eq!(cx.delivered_system_notifications().len(), 1);
        assert!(
            !cx.delivered_system_notifications()[0]
                .body
                .contains("Duplicate completion")
        );

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Second", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        assert!(cx.delivered_system_notifications().is_empty());

        connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications().len(), 1);
        assert_eq!(cx.delivered_system_notifications()[0].tag, first_tag);
    }

    #[gpui::test]
    async fn test_reported_action_notification_replaced_by_direct_idle(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        cx.deactivate_window();
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::RequiresAction(acp_v2::RequiresActionStateUpdate::new()),
                    cx,
                )
                .expect("reported action");
        });
        conversation_view.update_in(cx, |view, window, cx| {
            view.notify_for_action("Waiting for input", window, cx);
        });
        assert_eq!(cx.delivered_system_notifications().len(), 1);
        assert!(
            cx.delivered_system_notifications()[0]
                .body
                .contains("Waiting for input")
        );

        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(
                        acp_v2::IdleStateUpdate::new().stop_reason(acp_v2::StopReason::EndTurn),
                    ),
                    cx,
                )
                .expect("direct idle");
        });
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications().len(), 1);
        assert!(
            !cx.delivered_system_notifications()[0]
                .body
                .contains("Waiting for input"),
            "completion should replace the unresolved action notification"
        );
    }

    #[gpui::test]
    async fn test_child_request_cleanup_preserves_root_completion_notification(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        let root =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        cx.deactivate_window();
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("Finish", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        connection.end_turn(root_session_id.clone(), acp_v1::StopReason::EndTurn);
        cx.run_until_parked();
        let completion = cx.delivered_system_notifications()[0].body.clone();
        assert!(!completion.contains("Waiting for input"));

        let project = conversation_view.read_with(cx, |view, _| view.project.clone());
        let child = cx.update(|_, cx| {
            create_test_acp_thread(
                Some(root_session_id),
                "child",
                Rc::new(connection),
                project,
                cx,
            )
        });
        conversation_view.update_in(cx, |view, window, cx| {
            view.add_subagent_thread_view(child.clone(), window, cx);
        });
        let child_session_id = child.read_with(cx, |thread, _| thread.session_id().clone());
        let elicitation_id = child.update(cx, |thread, cx| {
            let (id, response) = thread
                .request_elicitation_with_id(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(child_session_id),
                            acp_v2::ElicitationSchema::new().string("name", true),
                        ),
                        "Provide a name",
                    ),
                    cx,
                )
                .expect("child request");
            response.detach();
            id
        });
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications()[0].body, completion);

        child.update(cx, |thread, cx| {
            thread.cancel_elicitation(&elicitation_id, cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications().len(), 1);
        assert_eq!(cx.delivered_system_notifications()[0].body, completion);
    }

    #[gpui::test]
    async fn test_no_notification_when_queued_message_will_be_auto_sent(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("first", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        let session_id = conversation_view.read_with(cx, |view, cx| {
            view.active_thread()
                .unwrap()
                .read(cx)
                .thread
                .read(cx)
                .session_id()
                .clone()
        });

        active_thread(&conversation_view, cx).update_in(cx, |thread, window, cx| {
            thread.add_to_queue(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "queued".to_string(),
                ))],
                vec![],
                window,
                cx,
            );
        });

        cx.deactivate_window();
        cx.run_until_parked();

        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                    "first response".into(),
                )),
                cx,
            );
            connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
        });

        cx.run_until_parked();

        assert_eq!(
            cx.delivered_system_notifications().len(),
            0,
            "No notification should fire when a queued message will be auto-sent on Stopped"
        );
    }

    #[gpui::test]
    async fn test_auto_sending_queued_messages_preserves_focus(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        let (background_conversation, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(background_conversation.clone(), cx);
        let background_thread = active_thread(&background_conversation, cx);
        message_editor(&background_conversation, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("first", window, cx);
        });
        background_thread.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        let session_id = background_thread.update_in(cx, |view, window, cx| {
            view.add_to_queue(vec!["second".into()], vec![], window, cx);
            view.add_to_queue(vec!["third".into()], vec![], window, cx);
            view.thread.read(cx).session_id().clone()
        });

        let foreground_conversation = background_conversation.update_in(cx, |view, window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    view.agent.clone(),
                    view.connection_store.clone(),
                    view.connection_key.clone(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    view.workspace.clone(),
                    view.project.clone(),
                    view.thread_store.clone(),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();
        add_to_workspace(foreground_conversation.clone(), cx);
        let foreground_editor = message_editor(&foreground_conversation, cx);
        foreground_editor.update_in(cx, |editor, window, cx| {
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.simulate_input("before");

        for (remaining, expected_text) in [(1, "before typing"), (0, "before typing typing")] {
            connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn);
            cx.run_until_parked();

            background_thread.read_with(cx, |view, cx| {
                assert_eq!(view.message_queue.len(), remaining);
                assert_eq!(view.thread.read(cx).status(), ThreadStatus::Generating);
            });
            foreground_editor.update_in(cx, |editor, window, cx| {
                assert!(editor.focus_handle(cx).is_focused(window));
            });
            cx.simulate_input(" typing");
            assert_eq!(
                foreground_editor.read_with(cx, |editor, cx| editor.text(cx)),
                expected_text
            );
            assert!(
                message_editor(&background_conversation, cx)
                    .read_with(cx, |editor, cx| { editor.is_empty(cx) })
            );
        }
    }

    #[gpui::test]
    async fn test_manual_queued_message_sends_focus_composer(cx: &mut TestAppContext) {
        init_test(cx);

        for send_now in [false, true] {
            let (conversation, cx) =
                setup_conversation_view(StubAgentServer::default_response(), cx).await;
            add_to_workspace(conversation.clone(), cx);
            let thread_view = active_thread(&conversation, cx);
            thread_view.update_in(cx, |view, window, cx| {
                view.add_to_queue(vec!["queued".into()], vec![], window, cx);
                let entry = view.message_queue.first().expect("queued message");
                let id = entry.id;
                entry.editor.focus_handle(cx).focus(window, cx);
                if send_now {
                    view.send_queued_message_now(id, window, cx);
                } else {
                    view.send(window, cx);
                }
                assert!(view.message_queue.is_empty());
                assert!(view.message_editor.focus_handle(cx).is_focused(window));
            });
            cx.run_until_parked();
            message_editor(&conversation, cx).update_in(cx, |editor, window, cx| {
                assert!(editor.focus_handle(cx).is_focused(window));
            });
        }
    }

    #[gpui::test]
    async fn test_queued_message_steer_defaults_off_and_toggles(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let server = cx.update(|cx| {
            language_model::LanguageModelRegistry::test(cx);
            <dyn fs::Fs>::set_global(fs.clone(), cx);
            let thread_store = cx.new(|cx| ThreadStore::new(cx));
            NativeAgentServer::new(fs, thread_store)
        });
        let (conversation_view, cx) = setup_conversation_view(server, cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let native_thread = conversation_view
            .read_with(cx, |view, cx| view.as_native_thread(cx))
            .expect("native steering target");

        let id = active_thread(&conversation_view, cx).update_in(cx, |thread, window, cx| {
            thread.add_to_queue(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "queued".to_string(),
                ))],
                vec![],
                window,
                cx,
            );
            thread.message_queue.first_id().unwrap()
        });
        cx.run_until_parked();

        // Default: steering is off, so the message waits for end-of-generation
        // rather than interrupting the agent at the next boundary.
        active_thread(&conversation_view, cx).read_with(cx, |thread, _cx| {
            assert!(
                !thread.message_queue.front_wants_steer(),
                "steering should default off"
            );
        });

        assert!(!native_thread.read_with(cx, |thread, _| thread.end_turn_at_next_boundary()));
        active_thread(&conversation_view, cx).update(cx, |thread, cx| {
            thread.message_queue.toggle_steer(id);
            thread.sync_queue_flag_to_native_thread(cx);
        });
        active_thread(&conversation_view, cx).read_with(cx, |thread, _cx| {
            assert!(
                thread.message_queue.front_wants_steer(),
                "steering should be on after toggling"
            );
        });
        assert!(native_thread.read_with(cx, |thread, _| thread.end_turn_at_next_boundary()));
        active_thread(&conversation_view, cx).update(cx, |view, cx| {
            view.message_queue
                .entry_by_id_mut(id)
                .expect("front source")
                .content = vec![acp_v2::ContentBlock::Other(acp_v2::OtherContentBlock::new(
                "_future",
                Default::default(),
            ))];
            view.sync_queue_flag_to_native_thread(cx);
            assert!(view.message_queue.front_wants_steer());
        });
        assert!(!native_thread.read_with(cx, |thread, _| thread.end_turn_at_next_boundary()));
    }

    #[gpui::test]
    async fn test_receipt_submission_waits_for_echo_and_reported_idle(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let message_editor = message_editor(&conversation_view, cx);
        let finish_receipt = connection.defer_next_receipt_response();

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("receipt prompt", window, cx);
        });
        thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        let submission_id = thread_view.read_with(cx, |view, cx| {
            assert_eq!(view.thread.read(cx).entries().len(), 0);
            view.current_submission.expect("submission created")
        });
        let copy_selector: &'static str =
            Box::leak(format!("copy-submission-{}", submission_id.as_u64()).into_boxed_str());
        assert!(
            cx.debug_bounds(copy_selector).is_none(),
            "a fresh submission should not flash its status row"
        );
        cx.executor()
            .advance_clock(thread_view::UNSETTLED_SUBMISSION_REVEAL_DELAY);
        cx.run_until_parked();
        assert!(cx.debug_bounds(copy_selector).is_some());
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running state update");
        });
        cx.run_until_parked();
        thread_view.update_in(cx, |view, window, cx| {
            view.add_to_queue(vec!["queued".into()], vec![], window, cx);
        });
        finish_receipt
            .send(Ok(acp_v2::PromptResponse::new("receipt-echo")))
            .expect("receipt response pending");
        cx.run_until_parked();

        assert!(cx.debug_bounds(copy_selector).is_some());
        thread_view.read_with(cx, |view, cx| {
            assert_eq!(view.message_queue.len(), 1);
            assert!(view.turn_fields.turn_started_at.is_some());
            assert!(matches!(
                view.thread
                    .read(cx)
                    .submission(submission_id)
                    .map(|record| &record.state),
                Some(acp_thread::SubmissionState::Accepted { echoed: false, .. })
            ));
            assert!(view.thread.read(cx).entries().is_empty());
        });

        thread.update(cx, |thread, cx| {
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("receipt-echo").content(vec!["receipt prompt".into()]),
                    cx,
                )
                .expect("echo update");
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds(copy_selector).is_none());
        thread_view.read_with(cx, |view, cx| {
            assert!(matches!(
                view.thread
                    .read(cx)
                    .submission(submission_id)
                    .map(|record| &record.state),
                Some(acp_thread::SubmissionState::Accepted { echoed: true, .. })
            ));
            assert_eq!(view.thread.read(cx).entries().len(), 1);
            assert_eq!(view.message_queue.len(), 1);
            assert!(view.turn_fields.turn_started_at.is_some());
        });

        let finish_queued = connection.defer_next_receipt_response();
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                    cx,
                )
                .expect("idle state update");
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, _| {
            assert!(view.turn_fields.turn_started_at.is_none());
            assert_eq!(view.message_queue.len(), 0);
        });
        finish_queued
            .send(Ok(acp_v2::PromptResponse::new("queued-echo")))
            .expect("queued submission pending");
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_unconfirmed_activity_allows_manual_send_but_defers_automatic_queue(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation.clone(), cx);
        let view = active_thread(&conversation, cx);
        let thread = view.read_with(cx, |view, _| view.thread.clone());
        thread.update(cx, |thread, cx| thread.mark_activity_unconfirmed(cx));
        view.update_in(cx, |view, window, cx| {
            view.add_to_queue(vec!["queued".into()], vec![], window, cx);
            assert!(!view.send_queued_message_after_generation_stopped(false, window, cx));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("activity-unconfirmed").is_some());
        assert!(connection.take_receipt_prompt().is_none());
        let response = connection.defer_next_receipt_response();
        message_editor(&conversation, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("manual", window, cx);
        });
        cx.run_until_parked();
        let button = cx.debug_bounds("ICON-Send").expect("manual send button");
        cx.simulate_click(button.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            connection.take_receipt_prompt(),
            Some(vec!["manual".into()])
        );
        response
            .send(Ok(acp_v2::PromptResponse::new("manual")))
            .expect("receipt");
        thread.update(cx, |thread, cx| {
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("manual").content(vec!["manual".into()]),
                    cx,
                )
                .expect("echo");
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.thread.read(cx).status(), ThreadStatus::Unconfirmed);
            assert_eq!(view.message_queue.len(), 1);
            assert!(view.thread_error.is_none());
            assert!(view.turn_fields.turn_started_at.is_none());
            assert!(view.turn_fields.last_turn_duration.is_none());
            assert!(!view.generating_indicator_in_list);
        });
        let response = connection.defer_next_receipt_response();
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(
                        acp_v2::IdleStateUpdate::new().stop_reason(acp_v2::StopReason::Cancelled),
                    ),
                    cx,
                )
                .expect("first confirmed idle");
        });
        cx.run_until_parked();
        assert_eq!(
            connection.take_receipt_prompt(),
            Some(vec!["queued".into()])
        );
        response
            .send(Ok(acp_v2::PromptResponse::new("queued")))
            .expect("queued receipt");
        thread.update(cx, |thread, cx| {
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("queued").content(vec!["queued".into()]),
                    cx,
                )
                .expect("queued echo");
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("activity-unconfirmed").is_none());
        view.read_with(cx, |view, cx| {
            assert!(view.message_queue.is_empty());
            assert_eq!(view.thread.read(cx).activity_generation(), 0);
            assert!(view.turn_fields.last_turn_duration.is_none());
        });
    }

    #[gpui::test]
    async fn test_unknown_activity_hides_generating_without_ending_the_turn(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation.clone(), cx);
        let view = active_thread(&conversation, cx);
        let thread = view.read_with(cx, |view, _| view.thread.clone());

        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running");
        });
        cx.run_until_parked();
        let turn_started_at = view.read_with(cx, |view, _| {
            assert!(view.generating_indicator_in_list);
            view.turn_fields
                .turn_started_at
                .expect("reported activity starts a turn")
        });

        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Unknown(acp_v2::UnknownStateUpdate::new()),
                    cx,
                )
                .expect("unknown");
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("activity-unknown").is_some());
        view.read_with(cx, |view, _| {
            assert!(!view.generating_indicator_in_list);
            assert_eq!(view.turn_fields.turn_started_at, Some(turn_started_at));
            assert!(view.turn_fields.last_turn_duration.is_none());
        });

        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running again");
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("activity-unknown").is_none());
        view.read_with(cx, |view, _| {
            assert!(view.generating_indicator_in_list);
            assert_eq!(view.turn_fields.turn_started_at, Some(turn_started_at));
        });
    }

    #[gpui::test]
    async fn test_unconfirmed_stop_and_send_waits_for_confirmed_idle(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        let view = active_thread(&conversation, cx);
        let thread = view.read_with(cx, |view, _| view.thread.clone());
        thread.update(cx, |thread, cx| thread.mark_activity_unconfirmed(cx));
        let editor = message_editor(&conversation, cx);
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("after stop", window, cx)
        });
        let response = connection.defer_next_receipt_response();
        view.update_in(cx, |view, window, cx| view.interrupt_and_send(window, cx));
        cx.run_until_parked();
        assert_eq!(connection.take_cancel_calls().len(), 1);
        assert!(connection.take_receipt_prompt().is_none());
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "after stop"
        );
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::RequiresAction(acp_v2::RequiresActionStateUpdate::new()),
                    cx,
                )
                .expect("late blocked snapshot");
        });
        cx.run_until_parked();
        assert!(connection.take_receipt_prompt().is_none());
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                    cx,
                )
                .expect("confirmed idle");
        });
        cx.run_until_parked();
        assert_eq!(
            connection.take_receipt_prompt(),
            Some(vec!["after stop".into()])
        );
        response
            .send(Ok(acp_v2::PromptResponse::new("after-stop")))
            .expect("receipt");
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_reported_usage_counts_each_interval_once(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation, cx) = setup_conversation_view(
            StubAgentServer::new(StubAgentConnection::new().with_receipt_submissions(true)),
            cx,
        )
        .await;
        let view = active_thread(&conversation, cx);
        let thread = view.read_with(cx, |view, _| view.thread.clone());
        for output_tokens in [7, 7] {
            thread.update(cx, |thread, cx| {
                thread
                    .update_session_state(
                        acp_v2::StateUpdate::RequiresAction(
                            acp_v2::RequiresActionStateUpdate::new(),
                        ),
                        cx,
                    )
                    .expect("active interval");
                thread.add_output_tokens(Some(output_tokens - 3), cx);
            });
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert_eq!(view.turn_fields.turn_tokens, Some(output_tokens - 3));
            });
            thread.update(cx, |thread, cx| {
                thread.add_output_tokens(Some(3), cx);
                let idle: acp_v2::StateUpdate = serde_json::from_value(serde_json::json!({
                    "state": "idle", "stopReason": "end_turn"
                }))
                .expect("idle");
                thread
                    .update_session_state(idle.clone(), cx)
                    .expect("completion");
                thread
                    .update_session_state(idle, cx)
                    .expect("repeat in the same foreground update");
            });
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert_eq!(view.turn_fields.last_turn_tokens, Some(output_tokens));
                assert!(view.turn_fields.turn_started_at.is_none());
            });
        }
        thread.update(cx, |thread, cx| thread.add_output_tokens(Some(10), cx));
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.turn_fields.last_turn_tokens),
            Some(7),
            "background usage is not part of the finished turn"
        );
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("next interval");
        });
        cx.run_until_parked();
        let generation = thread.read_with(cx, |thread, _| thread.activity_generation());
        view.update(cx, |view, cx| {
            view.update_turn_tokens(
                acp_thread::OutputTokensUpdate::Snapshot {
                    activity_generation: generation - 1,
                    output_tokens: 99,
                },
                cx,
            )
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.turn_fields.turn_tokens),
            Some(0)
        );
        thread.update(cx, |thread, cx| {
            for output_tokens in [3, 5] {
                thread.update_token_usage(
                    Some(acp_thread::TokenUsage {
                        output_tokens,
                        ..Default::default()
                    }),
                    cx,
                );
            }
            thread.update_usage(acp_v2::UsageUpdate::new().used(10).size(100), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.turn_fields.turn_tokens),
            Some(8)
        );
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                    cx,
                )
                .expect("native-style completion without an idle usage payload");
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.turn_fields.last_turn_tokens),
            Some(8)
        );
    }

    #[gpui::test]
    async fn test_usage_events_from_previous_interval_do_not_enter_next_interval(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (conversation, cx) = setup_conversation_view(
            StubAgentServer::new(StubAgentConnection::new().with_receipt_submissions(true)),
            cx,
        )
        .await;
        let view = active_thread(&conversation, cx);
        let thread = view.read_with(cx, |view, _| view.thread.clone());
        thread.update(cx, |thread, cx| {
            for output_tokens in [3, 5] {
                thread
                    .update_session_state(
                        acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                        cx,
                    )
                    .expect("running");
                thread.update_token_usage(
                    Some(acp_thread::TokenUsage {
                        output_tokens,
                        ..Default::default()
                    }),
                    cx,
                );
                if output_tokens == 3 {
                    thread
                        .update_session_state(
                            acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                            cx,
                        )
                        .expect("first interval ends");
                }
            }
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.turn_fields.turn_tokens),
            Some(5)
        );
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                    cx,
                )
                .expect("cleanup");
        });
    }

    #[gpui::test]
    async fn test_reported_usage_survives_thread_view_recreation(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation, cx) = setup_conversation_view(
            StubAgentServer::new(StubAgentConnection::new().with_receipt_submissions(true)),
            cx,
        )
        .await;
        let view = active_thread(&conversation, cx);
        let thread = view.read_with(cx, |view, _| view.thread.clone());
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running");
            thread.add_output_tokens(Some(7), cx);
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                    cx,
                )
                .expect("idle");
        });
        cx.run_until_parked();
        let restored = conversation.update_in(cx, |view, window, cx| {
            let history = view.as_connected().expect("connected").conversation.clone();
            view.new_thread_view(thread.clone(), history, false, None, window, cx)
        });
        restored.read_with(cx, |view, _| {
            assert_eq!(view.turn_fields.last_turn_tokens, Some(7));
            assert!(view.turn_fields.turn_started_at.is_none());
        });
    }

    #[gpui::test]
    async fn test_partial_context_usage_displays_only_reported_values(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        add_to_workspace(conversation.clone(), cx);
        cx.simulate_accessibility_activation();
        let thread = active_thread(&conversation, cx).read_with(cx, |view, _| view.thread.clone());
        for (patch, expected_label) in [
            (
                json!({"cost": {"amount": 0.42, "currency": "USD"}}),
                Some("0.42 USD"),
            ),
            (json!({"used": 0}), Some("0 tokens used · 0.42 USD")),
            (
                json!({"used": null, "size": 10000}),
                Some("10k token window · 0.42 USD"),
            ),
            (json!({"cost": null}), Some("10k token window")),
            (
                json!({"size": u64::MAX}),
                Some("18446744073710M token window"),
            ),
            (json!({"size": null}), None),
            (
                json!({"cumulativeUsage": {"totalTokens": 1_200_000}}),
                Some("1.2M total tokens"),
            ),
            (json!({"cumulativeUsage": null}), None),
        ] {
            thread.update(cx, |thread, cx| {
                thread.update_usage(serde_json::from_value(patch).expect("usage patch"), cx);
            });
            cx.run_until_parked();
            let tree =
                cx.update(|window, _| window.debug_a11y_tree_json().expect("rendered thread"));
            if let Some(label) = expected_label {
                assert!(
                    tree.contains(&format!("\"{label}\"")),
                    "missing usage label {label}"
                );
            } else {
                assert!(
                    !tree.contains("token window")
                        && !tree.contains("tokens used")
                        && !tree.contains("total tokens")
                        && !tree.contains("0.42 USD")
                );
            }
        }
    }

    #[gpui::test]
    async fn test_legacy_usage_updates_preserve_additive_presentation(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new();
        let complete = connection.defer_next_prompt_response();
        let (conversation, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        let view = active_thread(&conversation, cx);
        let thread = view.read_with(cx, |view, _| view.thread.clone());
        message_editor(&conversation, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("legacy prompt", window, cx);
        });
        view.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        thread.update(cx, |thread, cx| {
            assert!(!thread.uses_reported_activity());
            for output_tokens in [3, 5] {
                thread.update_token_usage(
                    Some(acp_thread::TokenUsage {
                        output_tokens,
                        ..Default::default()
                    }),
                    cx,
                );
            }
            thread.update_usage(acp_v2::UsageUpdate::new().used(10).size(100), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.turn_fields.turn_tokens),
            Some(8)
        );
        complete
            .send(Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn)))
            .expect("legacy completion");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.turn_fields.last_turn_tokens),
            Some(8)
        );
    }

    #[gpui::test]
    async fn test_authentication_preserves_receipt_session_and_input(cx: &mut TestAppContext) {
        init_test(cx);
        for inserted in [false, true] {
            let method_id = acp_v2::AuthMethodId::new("login");
            let connection = StubAgentConnection::new()
                .with_receipt_submissions(true)
                .with_supports_load_session(true)
                .with_auth_methods(vec![acp_v2::AuthMethod::Agent(
                    acp_v2::AuthMethodAgent::new(method_id.clone(), "Sign in"),
                )]);
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
            add_to_workspace(conversation_view.clone(), cx);
            let thread_view = active_thread(&conversation_view, cx);
            let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
            let message_editor = message_editor(&conversation_view, cx);
            let respond = connection.defer_next_receipt_response();
            message_editor.update_in(cx, |editor, window, cx| {
                editor.set_text("retain this prompt", window, cx);
            });
            thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
            cx.run_until_parked();
            assert!(connection.take_receipt_prompt().is_some());
            let submission_id = thread.read_with(cx, |thread, _| {
                thread.latest_submission_id().expect("submission")
            });
            thread_view.update_in(cx, |view, window, cx| {
                view.add_to_queue(vec!["queued follow-up".into()], vec![], window, cx);
            });
            if inserted {
                respond
                    .send(Ok(acp_v2::PromptResponse::new("accepted")))
                    .expect("receipt");
                thread.update(cx, |thread, cx| {
                    thread
                        .upsert_user_message(
                            acp_v2::UserMessage::new("accepted")
                                .content(vec!["retain this prompt".into()]),
                            cx,
                        )
                        .expect("retained accepted message");
                    thread
                        .update_session_state(
                            acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                            cx,
                        )
                        .expect("running");
                });
                cx.run_until_parked();
                thread.update(cx, |thread, cx| {
                    thread
                        .update_session_state(
                            acp_v2::StateUpdate::Idle(
                                acp_v2::IdleStateUpdate::new().stop_reason(
                                    acp_v2::StopReason::Error(
                                        acp_v2::ErrorStopReason::new()
                                            .error(acp_v2::Error::new(-32000, "Sign in")),
                                    ),
                                ),
                            ),
                            cx,
                        )
                        .expect("post-insertion authentication failure");
                });
            } else {
                respond
                    .send(Err(anyhow!(acp_v2::Error::new(-32000, "Sign in"))))
                    .expect("rejection");
            }
            cx.run_until_parked();
            thread_view.read_with(cx, |view, _| {
                assert!(matches!(
                    view.thread_error,
                    Some(ThreadError::AuthenticationRequired(_))
                ));
            });
            message_editor.update_in(cx, |editor, window, cx| {
                editor.set_text("newer draft", window, cx);
            });
            let authenticate = cx
                .debug_bounds("authenticate-submission")
                .expect("authentication");
            cx.simulate_click(authenticate.center(), gpui::Modifiers::default());
            cx.run_until_parked();
            assert_eq!(
                message_editor.read_with(cx, |editor, cx| editor.text(cx)),
                "newer draft"
            );

            for cancelled in [false, true] {
                let login = connection.defer_next_authenticate_response();
                conversation_view.update_in(cx, |view, window, cx| {
                    view.authenticate(method_id.clone(), window, cx)
                });
                login
                    .send(Err(if cancelled {
                        anyhow!(acp_v2::Error::new(-32800, "Authentication cancelled"))
                    } else {
                        anyhow!("Authentication failed")
                    }))
                    .expect("authentication response");
                cx.run_until_parked();
                conversation_view.read_with(cx, |view, cx| {
                    assert!(matches!(
                        &view.as_connected().expect("connection").auth_state,
                        AuthState::Unauthenticated {
                            pending_auth_method: None,
                            description: Some(_),
                            ..
                        }
                    ));
                    assert_eq!(view.root_thread_view().expect("same view"), thread_view);
                    assert_eq!(thread_view.read(cx).thread, thread);
                });
                assert_eq!(
                    message_editor.read_with(cx, |editor, cx| editor.text(cx)),
                    "newer draft"
                );
                assert!(connection.take_receipt_prompt().is_none());
            }
            let login = connection.defer_next_authenticate_response();
            conversation_view.update_in(cx, |view, window, cx| {
                view.authenticate(method_id.clone(), window, cx)
            });
            login.send(Ok(())).expect("successful login");
            cx.run_until_parked();
            conversation_view.read_with(cx, |view, _| {
                assert!(
                    view.as_connected()
                        .expect("authenticated")
                        .auth_state
                        .is_ok()
                );
                assert_eq!(
                    view.root_thread_view().expect("same view after login"),
                    thread_view
                );
            });
            thread_view.read_with(cx, |view, cx| {
                assert_eq!(view.thread, thread);
                assert_eq!(view.message_editor.read(cx).text(cx), "newer draft");
                assert_eq!(view.message_queue.len(), 1);
                assert!(view.message_queue.auto_send_candidate(false).is_none());
                assert!(view.thread_error.is_none());
            });
            thread.read_with(cx, |thread, _| {
                let original = thread.submission(submission_id).expect("retained original");
                assert_eq!(original.content.as_ref(), &["retain this prompt".into()]);
                assert_eq!(
                    matches!(original.state, acp_thread::SubmissionState::Accepted { .. }),
                    inserted
                );
                assert_eq!(
                    matches!(original.state, acp_thread::SubmissionState::Failed(_)),
                    !inserted
                );
                assert_eq!(thread.foreground_activity(), ForegroundActivity::Idle);
            });
            assert!(
                connection.take_receipt_prompt().is_none(),
                "login must not resend input or drain the queue"
            );
        }
    }

    #[gpui::test]
    async fn test_receipt_recovery_preserves_draft_and_copies_failed_submission(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let message_editor = message_editor(&conversation_view, cx);
        let reject = connection.defer_next_receipt_response();
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("first rejected text", window, cx);
        });
        thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        let first_id = thread.read_with(cx, |thread, _| {
            thread.latest_submission_id().expect("first submission")
        });
        reject
            .send(Err(anyhow!("first rejected")))
            .expect("rejection receiver");
        cx.run_until_parked();
        assert!(thread_view.read_with(cx, |view, _| view.thread_error.is_some()));
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running after rejection");
        });
        cx.run_until_parked();
        assert!(thread_view.read_with(cx, |view, _| view.thread_error.is_some()));
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                    cx,
                )
                .expect("idle after independent activity");
        });
        cx.run_until_parked();

        let accept = connection.defer_next_receipt_response();
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("second un-echoed text", window, cx);
        });
        thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        let second_id = thread.read_with(cx, |thread, _| {
            thread.latest_submission_id().expect("second submission")
        });
        accept
            .send(Ok(acp_v2::PromptResponse::new("second-echo")))
            .expect("receipt receiver");
        cx.run_until_parked();
        cx.executor()
            .advance_clock(thread_view::UNSETTLED_SUBMISSION_REVEAL_DELAY);
        cx.run_until_parked();
        thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread
                    .recoverable_submissions()
                    .map(|(id, _)| id)
                    .collect::<Vec<_>>(),
                [first_id, second_id]
            );
        });
        let first_copy: &'static str =
            Box::leak(format!("copy-submission-{}", first_id.as_u64()).into_boxed_str());
        let second_copy: &'static str =
            Box::leak(format!("copy-submission-{}", second_id.as_u64()).into_boxed_str());
        let first_restore: &'static str =
            Box::leak(format!("restore-submission-{}", first_id.as_u64()).into_boxed_str());
        assert!(cx.debug_bounds(first_copy).is_some());
        assert!(cx.debug_bounds(second_copy).is_some());
        let copy = cx
            .debug_bounds(first_copy)
            .expect("failed submission copy button");
        cx.simulate_click(copy.center(), gpui::Modifiers::default());
        assert_eq!(
            cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some("first rejected text".to_string())
        );

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("keep this draft", window, cx);
        });
        let restore = cx
            .debug_bounds(first_restore)
            .expect("failed submission restore button");
        cx.simulate_click(restore.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            message_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "keep this draft"
        );
        assert!(thread.read_with(cx, |thread, _| thread.submission(first_id).is_some()));
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("", window, cx);
        });
        let restore = cx
            .debug_bounds(first_restore)
            .expect("failed submission remains restorable");
        cx.simulate_click(restore.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            message_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "first rejected text"
        );
        thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread
                    .submission(first_id)
                    .expect("retained original")
                    .content
                    .as_ref(),
                &[acp_v2::ContentBlock::from("first rejected text")],
            );
        });
        assert!(cx.debug_bounds(first_copy).is_some());
        thread.update(cx, |thread, cx| thread.forget_submission(first_id, cx));
        cx.run_until_parked();
        assert!(thread.read_with(cx, |thread, _| thread.submission(first_id).is_none()));
        assert!(cx.debug_bounds(first_copy).is_none());
        assert!(cx.debug_bounds(second_copy).is_some());
    }

    #[gpui::test]
    async fn test_reconnect_without_full_replay_keeps_saved_input(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let editor = message_editor(&conversation_view, cx);
        let _pending_sender = connection.defer_next_receipt_response();
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("unknown content", window, cx);
        });
        thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        let pending_id = thread.read_with(cx, |thread, _| {
            thread.latest_submission_id().expect("pending")
        });
        assert!(connection.take_receipt_prompt().is_some());
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("keep my draft", window, cx);
        });
        thread.update(cx, |thread, cx| thread.handle_connection_lost(cx));
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, cx| editor.text(cx)),
            "keep my draft"
        );
        conversation_view.update_in(cx, |view, window, cx| view.retry_connection(window, cx));
        cx.run_until_parked();
        conversation_view.read_with(cx, |view, _| {
            assert!(matches!(&view.server_state,
                ServerState::LoadError { error } if error.to_string().contains("full history replay")
            ));
            assert!(view.recovery.is_some());
        });
        let copy = cx
            .debug_bounds("copy-saved-agent-input")
            .expect("saved input remains accessible");
        cx.simulate_click(copy.center(), gpui::Modifiers::default());
        let saved: serde_json::Value = serde_json::from_str(
            &cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
                .expect("saved input"),
        )
        .expect("JSON export");
        assert_eq!(saved["draft"][0]["text"], "keep my draft");
        assert_eq!(saved["submissions"][0][0][0]["text"], "unknown content");
        thread.read_with(cx, |thread, _| {
            assert!(matches!(
                thread
                    .submission(pending_id)
                    .expect("original record")
                    .state,
                acp_thread::SubmissionState::Disconnected { receipt: None }
            ));
        });
        assert!(connection.take_receipt_prompt().is_none());
    }

    #[gpui::test]
    async fn test_hidden_command_marker_keeps_empty_editor_mode(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread.update(cx, |thread, cx| {
            thread
                .upsert_local_user_message(acp_thread::ClientUserMessageId::new(), Vec::new(), cx)
                .expect("retained command marker");
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            assert_eq!(view.thread.read(cx).entries().len(), 1);
            assert!(view.thread.read(cx).edit_target(0, cx).is_none());
            assert!(matches!(
                view.message_editor.read(cx).editor().read(cx).mode(),
                editor::EditorMode::Full { .. }
            ));
        });
        thread.update(cx, |thread, cx| {
            thread
                .upsert_local_user_message(
                    acp_thread::ClientUserMessageId::new(),
                    vec!["visible prompt".into()],
                    cx,
                )
                .expect("visible prompt");
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            assert!(matches!(
                view.message_editor.read(cx).editor().read(cx).mode(),
                editor::EditorMode::AutoHeight { .. }
            ));
        });
    }

    #[gpui::test]
    async fn test_cancel_failure_preserves_draft_and_queued_messages(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(language_model::init);
        for action in ["stop", "interrupt", "queued"] {
            let connection = StubAgentConnection::new().with_receipt_submissions(true);
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
            add_to_workspace(conversation_view.clone(), cx);
            let thread_view = active_thread(&conversation_view, cx);
            let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
            thread.update(cx, |thread, cx| {
                thread
                    .update_session_state(
                        acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                        cx,
                    )
                    .expect("reported running");
            });
            let editor = message_editor(&conversation_view, cx);
            editor.update_in(cx, |editor, window, cx| {
                editor.set_text("keep my draft", window, cx)
            });
            let queued = thread_view.update_in(cx, |view, window, cx| {
                view.add_to_queue(vec!["first queued".into()], vec![], window, cx);
                view.add_to_queue(vec!["second queued".into()], vec![], window, cx);
                view.message_queue
                    .iter()
                    .map(|entry| (entry.id, entry.content.clone()))
                    .collect::<Vec<_>>()
            });
            connection.set_next_cancel_error(anyhow!("cancel send failed"));
            thread_view.update_in(cx, |view, window, cx| match action {
                "stop" => view.cancel_generation(cx),
                "interrupt" => view.interrupt_and_send(window, cx),
                "queued" => {
                    let id = view.message_queue.last_id().expect("queued message");
                    view.send_queued_message_now(id, window, cx);
                }
                _ => unreachable!(),
            });
            cx.run_until_parked();
            assert!(
                connection.take_receipt_prompt().is_none(),
                "failed stop must not send"
            );
            assert_eq!(
                editor.read_with(cx, |editor, cx| editor.text(cx)),
                "keep my draft"
            );
            assert_eq!(
                thread.read_with(cx, |thread, _| thread.foreground_activity()),
                acp_thread::ForegroundActivity::Running
            );
            thread_view.update_in(cx, |view, window, cx| {
                assert!(view.thread_error.is_some());
                assert_eq!(
                    view.message_queue
                        .iter()
                        .map(|entry| (entry.id, entry.content.clone()))
                        .collect::<Vec<_>>(),
                    queued
                );
                assert!(
                    !view.send_queued_message_after_generation_stopped(false, window, cx),
                    "failed stop leaves queue paused"
                );
            });
        }
    }

    #[gpui::test]
    async fn test_reported_stale_stop_and_token_limit_do_not_send_queue(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread_view.update_in(cx, |view, window, cx| {
            view.should_be_following = true;
            view.add_to_queue(vec!["queued".into()], vec![], window, cx);
        });
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running A");
        });
        cx.run_until_parked();
        let generation_a = thread.read_with(cx, |thread, _| thread.activity_generation());
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                    cx,
                )
                .expect("idle A");
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running B");
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, _| {
            assert_eq!(view.message_queue.len(), 1);
            assert!(view.should_be_following);
        });
        assert!(thread.read_with(cx, |thread, _| thread.activity_generation() > generation_a));
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                    cx,
                )
                .expect("idle B");
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running C");
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(
                        acp_v2::IdleStateUpdate::new().stop_reason(acp_v2::StopReason::MaxTokens),
                    ),
                    cx,
                )
                .expect("token limit");
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            assert!(matches!(
                view.thread_error,
                Some(ThreadError::MaxOutputTokens)
            ));
            assert_eq!(view.message_queue.len(), 1);
            assert!(!view.should_be_following);
            assert!(view.turn_fields.turn_started_at.is_none());
            assert!(view.turn_fields._turn_timer_task.is_none());
            assert_eq!(
                view.turn_fields.last_turn_duration,
                thread.read(cx).activity_duration(),
            );
        });
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("independent running");
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new()),
                    cx,
                )
                .expect("independent idle");
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            assert!(matches!(
                view.thread_error,
                Some(ThreadError::MaxOutputTokens)
            ));
            assert_eq!(view.message_queue.len(), 1);
            assert!(view.turn_fields.turn_started_at.is_none());
            assert!(view.turn_fields._turn_timer_task.is_none());
            assert_eq!(
                view.turn_fields.last_turn_duration,
                thread.read(cx).activity_duration(),
            );
        });
    }

    #[gpui::test]
    async fn test_reported_error_after_acceptance_pauses_queue(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(language_model::init);
        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let finish_receipt = connection.defer_next_receipt_response();
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("accepted work", window, cx);
        });
        thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();
        finish_receipt
            .send(Ok(acp_v2::PromptResponse::new("accepted-message")))
            .expect("pending receipt");
        cx.run_until_parked();
        let submission_id =
            thread_view.read_with(cx, |view, _| view.current_submission.expect("submission"));
        thread_view.update_in(cx, |view, window, cx| {
            view.add_to_queue(vec!["follow-up".into()], vec![], window, cx);
        });
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running local work");
            thread
                .report_local_execution_error(
                    Arc::new(anyhow!(LanguageModelCompletionError::NoApiKey {
                        provider: ZED_CLOUD_PROVIDER_NAME,
                    })),
                    cx,
                )
                .expect("failed local work");
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, _| {
            let Some(ThreadError::NoCredentials { provider }) = &view.thread_error else {
                panic!("local provider error classification should be retained");
            };
            assert_eq!(provider.to_string(), ZED_CLOUD_PROVIDER_NAME.to_string());
            assert_eq!(view.message_queue.len(), 1);
            assert!(view.message_queue.auto_send_candidate(false).is_none());
        });
        for (details, expected_message, expected_code) in [
            (
                Some(acp_v2::Error::new(
                    acp_v2::ErrorCode::AuthRequired.into(),
                    "Sign in again",
                )),
                "Sign in again",
                None,
            ),
            (
                Some(acp_v2::Error::new(-32099, "Backend failed")),
                "Backend failed",
                Some("-32099"),
            ),
            (None, "Agent stopped because of an error", None),
        ] {
            thread.update(cx, |thread, cx| {
                thread
                    .update_session_state(
                        acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                        cx,
                    )
                    .expect("running");
                assert!(thread.local_execution_error().is_none());
                thread
                    .update_session_state(
                        acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new().stop_reason(
                            acp_v2::StopReason::Error(
                                acp_v2::ErrorStopReason::new().error(details),
                            ),
                        )),
                        cx,
                    )
                    .expect("failed work");
            });
            cx.run_until_parked();
            thread_view.read_with(cx, |view, cx| {
                match view.thread_error.as_ref().expect("reported error") {
                    ThreadError::AuthenticationRequired(message) => {
                        assert_eq!(message.as_ref(), expected_message);
                    }
                    ThreadError::Other {
                        message,
                        acp_error_code,
                    } => {
                        assert!(message.contains(expected_message));
                        assert_eq!(acp_error_code.as_deref(), expected_code);
                    }
                    error => panic!("unexpected error: {error:?}"),
                }
                assert_eq!(view.message_queue.len(), 1);
                assert!(view.message_queue.auto_send_candidate(false).is_none());
                assert!(view.turn_fields.turn_started_at.is_none());
                let thread = view.thread.read(cx);
                assert!(thread.had_error());
                assert!(thread.entries().is_empty());
                assert!(matches!(
                    thread
                        .submission(submission_id)
                        .expect("accepted work")
                        .state,
                    acp_thread::SubmissionState::Accepted { echoed: false, .. }
                ));
                assert_eq!(
                    thread
                        .recoverable_submissions()
                        .map(|(id, _)| id)
                        .collect::<Vec<_>>(),
                    [submission_id],
                );
            });
        }
    }

    #[gpui::test]
    async fn test_reported_subagent_failure_is_scoped_to_its_view(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new().with_receipt_submissions(true);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let root_view = active_thread(&conversation_view, cx);
        let (root, conversation) = root_view.read_with(cx, |view, _| {
            (view.thread.clone(), view.conversation.clone())
        });
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let child_session_id = acp_v2::SessionId::new("reported-child");
        let child_view = conversation_view.update_in(cx, |view, window, cx| {
            let child = create_test_acp_thread(
                Some(root_session_id),
                child_session_id.0.as_ref(),
                Rc::new(StubAgentConnection::new().with_receipt_submissions(true)),
                view.project.clone(),
                cx,
            );
            conversation.update(cx, |conversation, cx| {
                conversation.register_thread(child.clone(), cx);
            });
            let child_view =
                view.new_thread_view(child, conversation.clone(), false, None, window, cx);
            view.as_connected_mut()
                .expect("connected")
                .threads
                .insert(child_session_id, child_view.clone());
            child_view
        });
        root_view.update_in(cx, |view, window, cx| {
            view.add_to_queue(vec!["root follow-up".into()], vec![], window, cx);
        });
        child_view.update_in(cx, |view, window, cx| {
            view.add_to_queue(vec!["child follow-up".into()], vec![], window, cx);
            view.thread.update(cx, |thread, cx| {
                thread
                    .update_session_state(
                        acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                        cx,
                    )
                    .expect("child running");
                thread
                    .report_local_execution_error(Arc::new(anyhow!(MaxOutputTokensError)), cx)
                    .expect("child failure");
            });
        });
        cx.run_until_parked();
        child_view.read_with(cx, |view, _| {
            assert!(matches!(
                view.thread_error,
                Some(ThreadError::MaxOutputTokens)
            ));
            assert!(view.message_queue.auto_send_candidate(false).is_none());
        });
        root_view.read_with(cx, |view, _| {
            assert!(view.thread_error.is_none());
            assert!(view.message_queue.auto_send_candidate(false).is_some());
        });
    }

    #[gpui::test]
    async fn test_stale_send_result_preserves_new_prompt(cx: &mut TestAppContext) {
        init_test(cx);

        for (responses_are_errors, defer_contents) in [(false, false), (true, false), (true, true)]
        {
            let connection = StubAgentConnection::new();
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
            add_to_workspace(conversation_view.clone(), cx);
            let thread_view = active_thread(&conversation_view, cx);
            let message_editor = message_editor(&conversation_view, cx);

            let finish_first = connection.defer_next_prompt_response();
            message_editor.update_in(cx, |editor, window, cx| {
                editor.set_text("first", window, cx);
            });
            thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
            cx.run_until_parked();

            thread_view.update_in(cx, |view, _window, cx| view.cancel_generation(cx));
            cx.run_until_parked();
            let finish_second = connection.defer_next_prompt_response();
            message_editor.update_in(cx, |editor, window, cx| {
                editor.set_text("second", window, cx);
            });
            let finish_contents = if defer_contents {
                let (sender, receiver) = futures::channel::oneshot::channel();
                thread_view.update_in(cx, |view, window, cx| {
                    let contents = cx.spawn(async move |_, _| {
                        receiver.await?;
                        anyhow::Ok(Some((vec!["second".into()], Vec::new())))
                    });
                    view.send_content(contents, false, window, cx);
                });
                Some(sender)
            } else {
                thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
                None
            };
            cx.run_until_parked();

            thread_view.read_with(cx, |view, cx| {
                if defer_contents {
                    assert!(view.is_loading_contents);
                    assert_eq!(view.thread.read(cx).status(), ThreadStatus::Idle);
                } else {
                    assert_eq!(view.thread.read(cx).status(), ThreadStatus::Generating);
                    assert!(matches!(
                        view.in_flight_prompt(cx).as_deref(),
                        Some([acp_v2::ContentBlock::Text(text)]) if text.text == "second"
                    ));
                }
                assert!(view.thread_error.is_none());
            });

            let first_response = if responses_are_errors {
                Err(anyhow!("stale prompt failed"))
            } else {
                Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn))
            };
            finish_first
                .send(first_response)
                .expect("first prompt response should still be pending");
            cx.run_until_parked();
            if let Some(finish_contents) = finish_contents {
                finish_contents
                    .send(())
                    .expect("second contents are pending");
                cx.run_until_parked();
            }

            thread_view.read_with(cx, |view, cx| {
                assert_eq!(view.thread.read(cx).status(), ThreadStatus::Generating);
                assert!(view.turn_fields.turn_started_at.is_some());
                assert!(matches!(
                    view.in_flight_prompt(cx).as_deref(),
                    Some([acp_v2::ContentBlock::Text(text)]) if text.text == "second"
                ));
                assert!(view.thread_error.is_none());
            });

            let second_response = if responses_are_errors {
                Err(anyhow!("current prompt failed"))
            } else {
                Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn))
            };
            finish_second
                .send(second_response)
                .expect("second prompt response should be pending");
            cx.run_until_parked();
            thread_view.read_with(cx, |view, cx| {
                assert_eq!(view.thread.read(cx).status(), ThreadStatus::Idle);
                assert!(view.turn_fields.turn_started_at.is_none());
                if responses_are_errors {
                    assert!(matches!(
                        &view.thread_error,
                        Some(ThreadError::Other { message, .. }) if message.as_ref() == "current prompt failed"
                    ));
                    assert!(matches!(
                        view.in_flight_prompt(cx).as_deref(),
                        Some([acp_v2::ContentBlock::Text(text)]) if text.text == "second"
                    ));
                } else {
                    assert!(view.thread_error.is_none());
                    assert!(view.in_flight_prompt(cx).is_none());
                }
            });
        }
    }

    #[gpui::test]
    async fn test_queue_resumes_after_stop_and_new_message(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("first", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        active_thread(&conversation_view, cx).update_in(cx, |view, window, cx| {
            let source = vec![acp_v2::ContentBlock::Other(acp_v2::OtherContentBlock::new(
                "_future",
                Default::default(),
            ))];
            view.add_to_queue(source.clone(), vec![], window, cx);
            let id = view
                .message_queue
                .first_id()
                .expect("unsupported queued source");
            let latest = view.thread.read(cx).latest_submission_id();
            view.send_queued_message_now(id, window, cx);
            assert_eq!(
                view.message_queue
                    .entry_by_id(id)
                    .expect("source retained")
                    .content,
                source
            );
            assert!(view.message_queue.can_fast_track());
            view.send(window, cx);
            assert_eq!(
                view.message_queue
                    .entry_by_id(id)
                    .expect("fast-track source retained")
                    .content,
                source
            );
            assert!(!view.send_queued_message_after_generation_stopped(false, window, cx));
            assert_eq!(
                view.message_queue
                    .entry_by_id(id)
                    .expect("automatic source retained")
                    .content,
                source
            );
            assert_eq!(view.thread.read(cx).status(), ThreadStatus::Generating);
            assert_eq!(view.thread.read(cx).latest_submission_id(), latest);
            view.remove_from_queue(id, cx);
        });

        // Queue a follow-up while the agent is generating.
        active_thread(&conversation_view, cx).update_in(cx, |thread, window, cx| {
            thread.add_to_queue(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "queued".to_string(),
                ))],
                vec![],
                window,
                cx,
            );
        });

        // User stops generation: the queued message must NOT be sent.
        active_thread(&conversation_view, cx)
            .update_in(cx, |thread, _window, cx| thread.cancel_generation(cx));
        cx.run_until_parked();

        let queue_len = active_thread(&conversation_view, cx)
            .read_with(cx, |thread, _cx| thread.message_queue.len());
        assert_eq!(queue_len, 1, "stopping must not send the queued message");

        // User sends a new message, which should resume queue auto-processing.
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("second", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        let session_id = conversation_view.read_with(cx, |view, cx| {
            view.active_thread()
                .unwrap()
                .read(cx)
                .thread
                .read(cx)
                .session_id()
                .clone()
        });

        // When this generation completes, the queued message should be picked
        // up automatically (regression test for the "frozen queue" bug).
        connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
        cx.run_until_parked();

        let queue_len = active_thread(&conversation_view, cx)
            .read_with(cx, |thread, _cx| thread.message_queue.len());
        assert_eq!(
            queue_len, 0,
            "queued message should be auto-sent after the user re-engages"
        );
    }

    #[gpui::test]
    async fn test_notification_for_error(cx: &mut TestAppContext) {
        init_test(cx);

        let server = FakeAcpAgentServer::new();
        let (conversation_view, cx) = setup_conversation_view(server.clone(), cx).await;

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        cx.deactivate_window();
        server.fail_next_prompt();

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        assert!(!cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_session_notices_render_and_dismiss_outside_transcript(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let notice =
            acp_v1::Notice::new(acp_v1::NoticeSeverity::Error, "Optional integration failed")
                .description("**Plain text**, not Markdown. Work continues.");
        let shared_notice = acp_thread::notices::from_v1(notice.clone()).expect("shared notice");
        let custom_notice = acp_v2::Notice::new(
            acp_v2::NoticeSeverity::Other("_custom/β".into()),
            "**Plain text**, not Markdown",
        )
        .description("")
        .meta(acp_v2::Meta::from_iter([(
            "extension".into(),
            json!({"nested": [null, true, {"value": "retained"}]}),
        )]));
        thread.update(cx, |thread, cx| {
            thread
                .handle_session_update(acp_v1::SessionUpdate::Notice(notice), cx)
                .expect("notice should be accepted");
            thread.push_notice(custom_notice.clone(), cx);
            assert_eq!(
                thread.notices(),
                &[(0, shared_notice), (1, custom_notice.clone())]
            );
            assert!(thread.to_markdown(cx).is_empty());
        });
        cx.run_until_parked();

        thread_view.read_with(cx, |view, cx| {
            assert_eq!(view.list_state.item_count(), 0);
            assert!(view.thread.read(cx).entries().is_empty());
            assert!(!view.thread.read(cx).had_error());
        });
        let dismiss = cx
            .debug_bounds("dismiss-session-notice-0")
            .expect("the first notice should render a dismiss button");
        assert!(cx.debug_bounds("dismiss-session-notice-1").is_some());
        cx.simulate_click(dismiss.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.notices(), &[(1, custom_notice)]);
        });
        assert!(cx.debug_bounds("dismiss-session-notice-0").is_none());

        assert!(cx.debug_bounds("dismiss-session-notice-1").is_some());
        thread_view.update_in(cx, |view, window, cx| {
            view.focus_handle(cx).focus(window, cx);
            window.focus_next(cx);
        });
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").expect("valid keystroke"),
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("session-notices").is_none());
        thread_view.update_in(cx, |view, window, cx| {
            assert!(view.activation_focus_handle(cx).is_focused(window));
            assert_eq!(view.list_state.item_count(), 0);
            assert!(view.thread.read(cx).notices().is_empty());
        });
    }

    #[gpui::test]
    async fn test_registered_subagents_get_views_without_loading(cx: &mut TestAppContext) {
        init_test(cx);
        // This connection cannot load sessions, so views can only come from the registry.
        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        let root =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let (child, grandchild) = conversation_view.update(cx, |view, cx| {
            let child = create_test_acp_thread(
                Some(root_session_id),
                "child",
                Rc::new(connection.clone()),
                view.project.clone(),
                cx,
            );
            let grandchild = create_test_acp_thread(
                Some(acp_v2::SessionId::new("child")),
                "grandchild",
                Rc::new(connection.clone()),
                view.project.clone(),
                cx,
            );
            (child, grandchild)
        });

        // Registered before its parent has a view, as children replayed during a load are.
        child.update(cx, |child, cx| {
            child.register_subagent(grandchild.clone(), cx)
        });
        root.update(cx, |root, cx| root.register_subagent(child.clone(), cx));
        cx.run_until_parked();

        conversation_view.read_with(cx, |view, cx| {
            for thread in [&child, &grandchild] {
                let session_id = thread.read(cx).session_id().clone();
                let thread_view = view
                    .thread_view(&session_id)
                    .unwrap_or_else(|| panic!("missing view for {session_id}"));
                assert_eq!(&thread_view.read(cx).thread, thread);
            }
        });
    }

    #[gpui::test]
    async fn test_subagent_views_keep_the_root_thread_under_review(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        let root =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let workspace = conversation_view.read_with(cx, |view, _| view.workspace.clone());
        let reviewed_thread = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| AgentDiff::reviewed_thread(&workspace, cx))
        };
        assert_eq!(reviewed_thread(cx).as_ref(), Some(&root));

        let child = conversation_view.update(cx, |view, cx| {
            create_test_acp_thread(
                Some(root_session_id),
                "child",
                Rc::new(connection.clone()),
                view.project.clone(),
                cx,
            )
        });
        root.update(cx, |root, cx| root.register_subagent(child.clone(), cx));
        cx.run_until_parked();
        assert!(
            conversation_view.read_with(cx, |view, _| view
                .thread_view(&acp_v2::SessionId::new("child"))
                .is_some()),
            "the subagent got its view"
        );
        assert_eq!(reviewed_thread(cx).as_ref(), Some(&root));

        conversation_view.update_in(cx, |view, window, cx| {
            view.navigate_to_thread(acp_v2::SessionId::new("child"), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            reviewed_thread(cx).as_ref(),
            Some(&root),
            "opening a subagent keeps the conversation's edits under review"
        );
    }

    #[gpui::test]
    async fn test_subagent_card_state_follows_the_spawn_tool_call(cx: &mut TestAppContext) {
        use super::subagent_card::{SubagentCardState, SubagentEntries, SubagentStatus};

        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let thread = cx.update(|cx| {
            create_test_acp_thread(
                None,
                "parent",
                Rc::new(StubAgentConnection::new()),
                project,
                cx,
            )
        });
        let session_info = acp_v2::Meta::from_iter([(
            acp_thread::SUBAGENT_SESSION_INFO_META_KEY.into(),
            serde_json::to_value(acp_thread::SubagentSessionInfo {
                session_id: acp_v2::SessionId::new("child"),
                message_start_index: 2,
                message_end_index: Some(5),
            })
            .expect("subagent session info should serialize"),
        )]);

        for (id, label, status, output, expected_status, expected_error) in [
            (
                "running",
                "Explore",
                acp_v2::ToolCallStatus::InProgress,
                None,
                SubagentStatus::Running,
                None,
            ),
            (
                "completed",
                "Find the parser",
                acp_v2::ToolCallStatus::Completed,
                Some("Found it"),
                SubagentStatus::Completed,
                None,
            ),
            (
                "failed",
                "Fix the build",
                acp_v2::ToolCallStatus::Failed,
                Some("Model unavailable"),
                SubagentStatus::Failed,
                Some("Model unavailable"),
            ),
            (
                "user-canceled",
                "Explore",
                acp_v2::ToolCallStatus::Failed,
                Some("User canceled"),
                SubagentStatus::Canceled,
                None,
            ),
            (
                "canceled",
                "Explore",
                acp_v2::ToolCallStatus::Cancelled,
                None,
                SubagentStatus::Canceled,
                None,
            ),
        ] {
            let mut update = acp_v2::ToolCallUpdate::new(id)
                .title(label)
                .status(status)
                .meta(session_info.clone());
            if let Some(output) = output {
                update = update.content(vec![output.into()]);
            }
            thread
                .update(cx, |thread, cx| thread.upsert_wire_tool_call(update, cx))
                .expect("spawn tool call should apply");

            let state = thread.read_with(cx, |thread, cx| {
                let (_, tool_call) = thread
                    .tool_call(&acp_v2::ToolCallId::new(id))
                    .expect("spawn tool call should exist");
                SubagentCardState::from_tool_call(tool_call, cx)
            });
            assert_eq!(state.status, expected_status, "{id}");
            assert_eq!(state.error.as_deref(), expected_error, "{id}");
            assert_eq!(
                state.can_stop,
                expected_status == SubagentStatus::Running,
                "{id}"
            );
            assert_eq!(state.label.as_deref(), Some(label), "{id}");
            assert_eq!(
                state.entries,
                Some(SubagentEntries {
                    start: 2,
                    end: Some(5),
                }),
                "{id}"
            );
        }
    }

    #[gpui::test]
    async fn test_finished_subagent_tool_call_shows_its_runs_reported_outcome(
        cx: &mut TestAppContext,
    ) {
        use super::subagent_card::{SubagentCardState, SubagentStatus};

        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());
        let parent = cx.update(|cx| {
            create_test_acp_thread(None, "parent", connection.clone(), project.clone(), cx)
        });
        let parent_session_id = parent.read_with(cx, |thread, _| thread.session_id().clone());
        let reporting = cx.update(|cx| {
            create_test_acp_subagent(
                parent_session_id.clone(),
                "reporting",
                connection.clone(),
                project.clone(),
                cx,
            )
        });
        let silent = cx.update(|cx| {
            create_test_acp_subagent(
                parent_session_id.clone(),
                "silent",
                connection.clone(),
                project.clone(),
                cx,
            )
        });
        let without_association = cx.update(|cx| {
            create_test_acp_thread(
                Some(parent_session_id),
                "unassociated",
                connection,
                project,
                cx,
            )
        });
        for subagent in [&reporting, &silent, &without_association] {
            subagent
                .update(cx, |subagent, cx| {
                    subagent.upsert_assistant_message(
                        acp_v2::AgentMessage::new("work").content(vec!["Working".into()]),
                        cx,
                    )
                })
                .expect("subagent work");
        }
        reporting
            .update(cx, |subagent, cx| {
                subagent.update_session_state(
                    acp_v2::StateUpdate::Idle(
                        acp_v2::IdleStateUpdate::new().stop_reason(acp_v2::StopReason::Cancelled),
                    ),
                    cx,
                )
            })
            .expect("reported outcome");

        let spawn = |id: &str, status, end, cx: &mut TestAppContext| {
            let session_info = acp_v2::Meta::from_iter([(
                acp_thread::SUBAGENT_SESSION_INFO_META_KEY.into(),
                serde_json::to_value(acp_thread::SubagentSessionInfo {
                    session_id: acp_v2::SessionId::new("child"),
                    message_start_index: 0,
                    message_end_index: end,
                })
                .expect("subagent session info should serialize"),
            )]);
            parent
                .update(cx, |thread, cx| {
                    thread.upsert_wire_tool_call(
                        acp_v2::ToolCallUpdate::new(id)
                            .title("Explore")
                            .status(status)
                            .content(vec!["Found it".into()])
                            .meta(session_info),
                        cx,
                    )
                })
                .expect("spawn tool call should apply");
        };
        spawn("finished", acp_v2::ToolCallStatus::Completed, Some(0), cx);
        spawn("running", acp_v2::ToolCallStatus::InProgress, None, cx);

        for (id, subagent, expected) in [
            ("finished", &reporting, SubagentStatus::Canceled),
            ("finished", &silent, SubagentStatus::Completed),
            ("finished", &without_association, SubagentStatus::Completed),
            ("running", &reporting, SubagentStatus::Running),
        ] {
            let state = cx.update(|cx| {
                let parent = parent.read(cx);
                let (_, tool_call) = parent
                    .tool_call(&acp_v2::ToolCallId::new(id))
                    .expect("spawn tool call should exist");
                SubagentCardState::for_subagent_tool_call(tool_call, Some(subagent.read(cx)), cx)
            });
            let subagent_id = subagent.read_with(cx, |subagent, _| subagent.session_id().clone());
            assert_eq!(state.status, expected, "{id} with {subagent_id}");
        }
    }

    #[gpui::test]
    async fn test_retried_subagent_tool_call_shows_the_retry_state(cx: &mut TestAppContext) {
        use super::subagent_card::{SubagentCardState, SubagentEntries, SubagentStatus};

        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());
        let parent = cx.update(|cx| {
            create_test_acp_thread(None, "parent", connection.clone(), project.clone(), cx)
        });
        let parent_session_id = parent.read_with(cx, |thread, _| thread.session_id().clone());
        let subagent = cx.update(|cx| {
            create_test_acp_subagent(parent_session_id, "child", connection, project, cx)
        });
        subagent.update(cx, |subagent, cx| {
            subagent
                .update_subagent_association(
                    &acp_v2::SubagentUpdate::new("child").capabilities(
                        acp_v2::SubagentSessionCapabilities::new()
                            .cancel(acp_v2::SessionCancelCapabilities::new()),
                    ),
                    cx,
                )
                .expect("ACP subagent")
        });
        let work = |id: &str, cx: &mut TestAppContext| {
            subagent
                .update(cx, |subagent, cx| {
                    subagent.upsert_assistant_message(
                        acp_v2::AgentMessage::new(id).content(vec!["Working".into()]),
                        cx,
                    )
                })
                .expect("subagent work");
        };
        let report = |state: acp_v2::StateUpdate, cx: &mut TestAppContext| {
            subagent
                .update(cx, |subagent, cx| subagent.update_session_state(state, cx))
                .expect("reported state");
        };
        let idle = |stop_reason: acp_v2::StopReason| {
            acp_v2::StateUpdate::Idle(acp_v2::IdleStateUpdate::new().stop_reason(stop_reason))
        };
        let mut failure = acp_v2::Error::internal_error();
        failure.message = "connection error".into();
        // The retry's work is a new entry in the same run, with no new message.
        let retry_work = |cx: &mut TestAppContext| {
            subagent
                .update(cx, |subagent, cx| {
                    subagent.upsert_wire_tool_call(
                        acp_v2::ToolCallUpdate::new("retry-read")
                            .title("Read file")
                            .status(acp_v2::ToolCallStatus::Completed),
                        cx,
                    )
                })
                .expect("retry work");
        };

        work("first", cx);
        report(
            idle(acp_v2::StopReason::Error(
                acp_v2::ErrorStopReason::new().error(failure.clone()),
            )),
            cx,
        );
        let session_info = acp_v2::Meta::from_iter([(
            acp_thread::SUBAGENT_SESSION_INFO_META_KEY.into(),
            serde_json::to_value(acp_thread::SubagentSessionInfo {
                session_id: acp_v2::SessionId::new("child"),
                message_start_index: 0,
                message_end_index: Some(0),
            })
            .expect("subagent session info should serialize"),
        )]);
        parent
            .update(cx, |thread, cx| {
                thread.upsert_wire_tool_call(
                    acp_v2::ToolCallUpdate::new("spawn")
                        .title("Explore")
                        .status(acp_v2::ToolCallStatus::Failed)
                        .content(vec!["connection error".into()])
                        .meta(session_info),
                    cx,
                )
            })
            .expect("spawn tool call should apply");
        let card = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let (_, tool_call) = parent
                    .read(cx)
                    .tool_call(&acp_v2::ToolCallId::new("spawn"))
                    .expect("spawn tool call should exist");
                SubagentCardState::for_subagent_tool_call(tool_call, Some(subagent.read(cx)), cx)
            })
        };
        let assert_card = |status, can_stop, end, cx: &mut TestAppContext| {
            let card = card(cx);
            assert_eq!(card.status, status);
            assert_eq!(card.error, None);
            assert_eq!(card.can_stop, can_stop);
            assert_eq!(card.entries, Some(SubagentEntries { start: 0, end }));
        };
        assert_eq!(card(cx).status, SubagentStatus::Failed);

        report(
            acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
            cx,
        );
        assert_card(SubagentStatus::Running, true, Some(0), cx);
        retry_work(cx);
        report(idle(acp_v2::StopReason::EndTurn), cx);
        assert_card(SubagentStatus::Completed, false, Some(1), cx);

        // A later message to the subagent starts a run of its own.
        subagent.update(cx, |subagent, cx| {
            subagent.push_user_content_block(None, "Next task".into(), cx)
        });
        report(
            acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
            cx,
        );
        assert_card(SubagentStatus::Completed, false, Some(1), cx);
        work("next", cx);
        report(
            idle(acp_v2::StopReason::Error(
                acp_v2::ErrorStopReason::new().error(failure),
            )),
            cx,
        );
        assert_card(SubagentStatus::Completed, false, Some(1), cx);
    }

    #[gpui::test]
    async fn test_referenced_subagents_load_only_without_the_subagents_rfd(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        for announces_subagents in [false, true] {
            let connection = StubAgentConnection::new()
                .with_supports_load_session(true)
                .with_announced_subagents(announces_subagents);
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(connection), cx).await;
            let root_session_id = active_thread(&conversation_view, cx)
                .read_with(cx, |view, _| view.session_id.clone());
            let referenced = acp_v2::SessionId::new("referenced");
            conversation_view.update(cx, |view, cx| {
                view.load_subagent_session(referenced.clone(), root_session_id, cx);
            });
            cx.run_until_parked();
            assert_eq!(
                conversation_view.read_with(cx, |view, _| view.thread_view(&referenced).is_some()),
                !announces_subagents,
                "a session a tool call references is loaded only where the RFD does not apply"
            );
        }
    }

    #[gpui::test]
    async fn test_concurrent_subagent_loads_create_one_thread_view(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) = setup_conversation_view(FakeAcpAgentServer::new(), cx).await;
        let root_session_id =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.session_id.clone());
        let subagent_session_id = acp_v2::SessionId::new("subagent");
        let created_views = Rc::new(RefCell::new(Vec::new()));
        let _subscription = cx.update(|_, cx| {
            cx.observe_new::<ThreadView>({
                let created_views = created_views.clone();
                let subagent_session_id = subagent_session_id.clone();
                move |view, _, cx| {
                    if view.session_id == subagent_session_id {
                        created_views.borrow_mut().push(cx.entity_id());
                    }
                }
            })
        });

        conversation_view.update(cx, |view, cx| {
            for _ in 0..2 {
                view.load_subagent_session(
                    subagent_session_id.clone(),
                    root_session_id.clone(),
                    cx,
                );
            }
            assert_eq!(view.as_connected().expect("connected").threads.len(), 1);
        });
        cx.run_until_parked();

        let restored_view = conversation_view.read_with(cx, |view, cx| {
            let connected = view.as_connected().expect("connected");
            assert_eq!(connected.threads.len(), 2);
            assert_eq!(connected.conversation.read(cx).subscriptions.len(), 2);
            connected
                .threads
                .get(&subagent_session_id)
                .expect("restored subagent")
                .clone()
        });
        assert_eq!(
            created_views.borrow().as_slice(),
            &[restored_view.entity_id()]
        );
    }

    #[gpui::test]
    async fn test_session_notices_stay_with_background_session_without_metadata_updates(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let connection = StubAgentConnection::new().with_supports_load_session(true);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let root_thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let root_session_id = root_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let other_session_id = acp_v2::SessionId::new("other-session");
        conversation_view.update(cx, |view, cx| {
            view.load_subagent_session(other_session_id.clone(), root_session_id.clone(), cx);
        });
        cx.run_until_parked();

        let baseline_updated_at = Instant::now();
        conversation_view.update_in(cx, |view, window, cx| {
            view.set_updated_at(baseline_updated_at, cx);
            view.navigate_to_thread(other_session_id.clone(), window, cx);
        });
        cx.run_until_parked();
        let metadata_updates = Rc::new(std::cell::Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&conversation_view, {
                let metadata_updates = metadata_updates.clone();
                move |_, _: &RootThreadUpdated, _| {
                    metadata_updates.set(metadata_updates.get() + 1);
                }
            })
        });

        cx.deactivate_window();
        cx.update(|_, cx| {
            connection.send_update(
                root_session_id.clone(),
                acp_v1::SessionUpdate::Notice(acp_v1::Notice::new(
                    acp_v1::NoticeSeverity::Error,
                    "Optional integration failed",
                )),
                cx,
            );
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("session-notices").is_none());
        assert!(cx.delivered_system_notifications().is_empty());
        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert_eq!(view.thread.read(cx).session_id(), &other_session_id);
            assert!(view.thread.read(cx).notices().is_empty());
        });

        conversation_view.update_in(cx, |view, window, cx| {
            window.activate_window();
            view.navigate_to_thread(root_session_id.clone(), window, cx);
        });
        cx.run_until_parked();
        let dismiss = cx
            .debug_bounds("dismiss-session-notice-0")
            .expect("the background notice should render when its session becomes active");
        cx.simulate_click(dismiss.center(), gpui::Modifiers::default());
        cx.run_until_parked();

        for session_id in [other_session_id, root_session_id] {
            conversation_view.update_in(cx, |view, window, cx| {
                view.navigate_to_thread(session_id, window, cx);
            });
            cx.run_until_parked();
            assert!(cx.debug_bounds("session-notices").is_none());
        }
        root_thread.read_with(cx, |thread, cx| {
            assert!(thread.notices().is_empty());
            assert!(thread.entries().is_empty());
            assert!(thread.to_markdown(cx).is_empty());
            assert!(!thread.had_error());
        });
        assert_eq!(metadata_updates.get(), 0);
        assert_eq!(
            conversation_view.read_with(cx, |view, cx| view.updated_at(cx)),
            Some(baseline_updated_at)
        );
    }

    #[gpui::test]
    async fn test_session_notices_scroll_without_hiding_composer(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        cx.simulate_resize(size(px(480.), px(480.)));
        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread.update(cx, |thread, cx| {
            for index in 0..8 {
                thread
                    .handle_session_update(
                        acp_v1::SessionUpdate::Notice(
                            acp_v1::Notice::new(
                                acp_v1::NoticeSeverity::Other("_advisory".into()),
                                "The optional documentation integration is unavailable",
                            )
                            .description(if index == 0 {
                                "Work continues using local files instead.\n".repeat(30)
                            } else {
                                "Work continues.\nUsing local files instead.".to_string()
                            }),
                        ),
                        cx,
                    )
                    .expect("notice should be accepted");
            }
        });
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        cx.run_until_parked();

        let notices = cx
            .debug_bounds("session-notices")
            .expect("notices received before mounting the view should render");
        let max_height = cx.update(|window, _| rems_from_px(192_f32).to_pixels(window.rem_size()));
        assert!(notices.size.height <= max_height);
        cx.simulate_event(gpui::ScrollEvent {
            position: notices.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-10_000.))),
            modifiers: gpui::Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        cx.run_until_parked();

        let dismiss = cx
            .debug_bounds("dismiss-session-notice-7")
            .expect("the final notice should be reachable by scrolling");
        assert!(dismiss.center().y >= notices.top());
        assert!(dismiss.center().y < notices.bottom());
        cx.simulate_click(dismiss.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.notices().len(), 7);
            assert!(thread.notices().iter().all(|(id, _)| *id != 7));
        });

        let editor = message_editor(&conversation_view, cx);
        for expanded in [false, true] {
            if expanded {
                thread.update(cx, |thread, cx| {
                    thread
                        .handle_session_update(
                            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                                "Work is continuing.".into(),
                            )),
                            cx,
                        )
                        .expect("message should be accepted");
                });
                active_thread(&conversation_view, cx)
                    .update(cx, |view, cx| view.set_editor_is_expanded(true, cx));
            }
            editor.update_in(cx, |editor, window, cx| editor.set_text("", window, cx));
            cx.run_until_parked();
            let editor_bounds = editor.read_with(cx, |editor, cx| {
                *editor
                    .editor()
                    .read(cx)
                    .last_bounds()
                    .expect("the composer should be laid out")
            });
            let viewport_size = cx.update(|window, _| window.viewport_size());
            assert!(editor_bounds.size.height > px(20.));
            assert!(editor_bounds.top() >= px(0.));
            assert!(editor_bounds.bottom() <= viewport_size.height);
            assert!(editor_bounds.left() >= px(0.));
            assert!(editor_bounds.right() <= viewport_size.width);
            cx.simulate_click(editor_bounds.center(), gpui::Modifiers::default());
            cx.simulate_keystrokes("c o n t i n u e");
            assert_eq!(editor.update(cx, |editor, cx| editor.text(cx)), "continue");
        }
    }

    #[gpui::test]
    async fn test_acp_server_exit_transitions_conversation_to_load_error_without_panic(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let server = FakeAcpAgentServer::new();
        let close_session_count = server.close_session_count();
        let (conversation_view, cx) = setup_conversation_view(server.clone(), cx).await;

        cx.run_until_parked();

        server.simulate_server_exit();
        cx.run_until_parked();

        conversation_view.read_with(cx, |view, _cx| {
            assert!(
                matches!(view.server_state, ServerState::LoadError { .. }),
                "Conversation should transition to LoadError when an ACP thread exits"
            );
        });

        release_dropped_entities(cx);
        assert_eq!(
            close_session_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "dropping the thread views after a thread exit should close the ACP session"
        );
    }

    #[gpui::test]
    async fn test_thread_view_seeds_existing_elicitation_form_state(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = PreloadedElicitationConnection::default();
        let elicitation_id = connection.elicitation_id.clone();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;

        let elicitation_id = elicitation_id
            .lock()
            .clone()
            .expect("connection should preload an elicitation");
        let active_thread = active_thread(&conversation_view, cx);
        active_thread.read_with(cx, |thread, _cx| {
            assert!(
                thread.has_elicitation_form_state(&elicitation_id),
                "pending form elicitations that predate ThreadView construction should be usable"
            );
        });
    }

    #[gpui::test]
    async fn test_resume_without_history_adds_notice(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::new(ResumeOnlyAgentConnection)),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    Some(ExistingSession::ById("resume-session".into())),
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project,
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        conversation_view.read_with(cx, |view, cx| {
            let state = view.active_thread().unwrap();
            assert!(state.read(cx).history_unavailable);
            assert_eq!(state.read(cx).list_state.item_count(), 0);
        });
    }

    #[derive(Clone, Default)]
    struct RestoredAvailableCommandsConnection {
        session_info_update: Option<acp_v1::SessionInfoUpdate>,
        load_response: Arc<Mutex<Option<futures::channel::oneshot::Receiver<()>>>>,
    }

    impl AgentConnection for RestoredAvailableCommandsConnection {
        fn agent_id(&self) -> AgentId {
            AgentId::new("restored-available-commands")
        }

        fn telemetry_id(&self) -> SharedString {
            "restored-available-commands".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            _work_dirs: PathList,
            cx: &mut App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            let thread = build_test_thread(
                self,
                project,
                "RestoredAvailableCommandsConnection",
                acp_v2::SessionId::new("new-session"),
                cx,
            );
            Task::ready(Ok(thread))
        }

        fn supports_load_session(&self) -> bool {
            true
        }

        fn load_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            _work_dirs: PathList,
            title: Option<SharedString>,
            cx: &mut App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            let session_info_update = self.session_info_update.clone();
            let load_response = self.load_response.lock().take();
            let thread = build_test_thread(
                self,
                project,
                "RestoredAvailableCommandsConnection",
                session_id,
                cx,
            );

            thread
                .update(cx, |thread, cx| {
                    thread.handle_session_update(
                        acp_v1::SessionUpdate::AvailableCommandsUpdate(
                            acp_v1::AvailableCommandsUpdate::new(vec![
                                acp_v1::AvailableCommand::new("help", "Get help"),
                            ]),
                        ),
                        cx,
                    )
                })
                .expect("available commands update should succeed");

            thread.update(cx, |thread, cx| {
                if let Some(title) = title {
                    thread.update_session_info(
                        acp_v2::SessionInfoUpdate::new().title(title.to_string()),
                        cx,
                    );
                }
                if let Some(update) = session_info_update {
                    thread
                        .handle_session_update(acp_v1::SessionUpdate::SessionInfoUpdate(update), cx)
                        .expect("session info update should succeed");
                }
            });

            if let Some(load_response) = load_response {
                cx.spawn(async move |_| {
                    load_response.await?;
                    Ok(thread)
                })
            } else {
                Task::ready(Ok(thread))
            }
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<gpui::Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            _params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<gpui::Result<acp_v1::PromptResponse>> {
            Task::ready(Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[gpui::test]
    async fn test_restored_threads_keep_available_commands(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::new(
                        RestoredAvailableCommandsConnection::default(),
                    )),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    Some(ExistingSession::ById("restored-session".into())),
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project,
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        let message_editor = message_editor(&conversation_view, cx);
        let editor =
            message_editor.update(cx, |message_editor, _cx| message_editor.editor().clone());
        let placeholder = editor.update(cx, |editor, cx| editor.placeholder_text(cx));

        active_thread(&conversation_view, cx).read_with(cx, |view, _cx| {
            let available_commands = view
                .session_capabilities
                .read()
                .available_commands()
                .to_vec();
            assert_eq!(available_commands.len(), 1);
            assert_eq!(available_commands[0].name(), "help");
            assert_eq!(available_commands[0].description(), "Get help");
        });

        assert_eq!(
            placeholder,
            Some("Message Test — @ to include context, / for commands".to_string())
        );

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("/help", window, cx);
        });

        let contents_result = message_editor
            .update(cx, |editor, cx| editor.contents(false, cx))
            .await;

        assert!(contents_result.is_ok());

        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _cx| view.thread.clone());
        let command_payload = json!({
            "type": "command",
            "name": "deploy",
            "description": "Updated command",
            "input": {
                "type": "_choice",
                "hint": "<not a text hint>",
                "options": ["staging", "production"],
                "_meta": { "extension": { "enabled": true } }
            },
            "_meta": { "custom": "preserved" }
        });
        let command: acp_v2::AvailableCommand =
            serde_json::from_value(command_payload.clone()).expect("valid future command input");
        thread.update(cx, |thread, cx| {
            thread.update_available_commands(vec![command], cx);
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, _cx| {
            let capabilities = view.session_capabilities.read();
            assert_eq!(
                serde_json::to_value(capabilities.available_commands())
                    .expect("serialize command definitions"),
                json!([command_payload])
            );
            let completions = capabilities.completion_commands();
            assert_eq!(completions.len(), 1);
            let completion = completions.first().expect("replacement command completion");
            assert_eq!(completion.name.as_ref(), "deploy");
            assert_eq!(completion.documentation.text(), "Updated command");
            assert!(!completion.requires_argument);
        });

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("/deploy", window, cx)
        });
        cx.run_until_parked();
        editor.update(cx, |editor, cx| {
            assert_eq!(editor.display_text(cx), "/deploy")
        });
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("/deploy free text", window, cx);
        });
        let (content, _) = message_editor
            .update(cx, |editor, cx| editor.contents(false, cx))
            .await
            .expect("unknown command input still permits text dispatch");
        assert_eq!(
            content,
            vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                "/deploy free text"
            ))]
        );

        thread.update(cx, |thread, cx| {
            thread.update_available_commands(Vec::new(), cx);
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, _cx| {
            let capabilities = view.session_capabilities.read();
            assert!(capabilities.available_commands().is_empty());
            assert!(capabilities.completion_commands().is_empty());
            assert!(!capabilities.has_slash_completions());
        });
        assert!(
            message_editor
                .update(cx, |editor, cx| editor.contents(false, cx))
                .await
                .is_err()
        );
    }

    #[gpui::test]
    async fn test_restored_title_uses_updates_received_before_load_completes(
        cx: &mut TestAppContext,
    ) {
        use crate::thread_metadata_store::ThreadMetadata;
        use chrono::Utc;
        use project::WorktreePaths;

        init_test(cx);
        for (index, (title, title_override)) in [
            (None, None),
            (Some("Current agent title"), None),
            (None, Some("User title")),
        ]
        .into_iter()
        .enumerate()
        {
            let fs = FakeFs::new(cx.executor());
            let project = Project::test(fs, [], cx).await;
            let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
                MultiWorkspace::test_new(project.clone(), window, cx)
            });
            let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
            let thread_id = ThreadId::new();
            let session_id = acp_v2::SessionId::new(format!("early-title-{index}"));
            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    store.save(
                        ThreadMetadata {
                            thread_id,
                            session_id: Some(session_id.clone()),
                            agent_id: AgentId::new("Test"),
                            title: Some("Old cached title".into()),
                            title_override: title_override.map(SharedString::from),
                            updated_at: Utc::now(),
                            created_at: Some(Utc::now()),
                            interacted_at: None,
                            worktree_paths: WorktreePaths::from_folder_paths(&PathList::default()),
                            remote_connection: None,
                            archived: false,
                        },
                        cx,
                    );
                });
            });

            let (finish_load, load_response) = futures::channel::oneshot::channel();
            let load_response = Arc::new(Mutex::new(Some(load_response)));
            let connection = RestoredAvailableCommandsConnection {
                session_info_update: Some(
                    acp_v1::SessionInfoUpdate::new().title(title.map(str::to_owned)),
                ),
                load_response: load_response.clone(),
            };
            let thread_store = cx.update(|_, cx| cx.new(|cx| ThreadStore::new(cx)));
            let connection_store =
                cx.update(|_, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));
            let conversation_view = cx.update(|window, cx| {
                cx.new(|cx| {
                    ConversationView::new(
                        Rc::new(StubAgentServer::new(connection)),
                        connection_store,
                        Agent::Custom { id: "Test".into() },
                        Some(ExistingSession::ById(session_id)),
                        Some(thread_id),
                        None,
                        Some("Old cached title".into()),
                        None,
                        workspace.downgrade(),
                        project,
                        Some(thread_store),
                        AgentThreadSource::AgentPanel,
                        window,
                        cx,
                    )
                })
            });
            add_to_workspace(conversation_view.clone(), cx);
            cx.run_until_parked();
            assert!(
                load_response.lock().is_none(),
                "load operation should have started"
            );
            conversation_view.read_with(cx, |view, _| {
                assert!(view.is_loading());
                assert!(view.root_thread_view().is_none());
            });
            cx.read(|cx| {
                assert_eq!(
                    ThreadMetadataStore::global(cx)
                        .read(cx)
                        .entry(thread_id)
                        .expect("cached metadata")
                        .title
                        .as_deref(),
                    Some("Old cached title")
                );
            });

            finish_load.send(()).expect("load should still be pending");
            cx.run_until_parked();
            let active = active_thread(&conversation_view, cx);
            active.read_with(cx, |view, cx| {
                assert_eq!(view.thread.read(cx).title().as_deref(), title);
                assert_eq!(
                    view.title_editor.read(cx).text(cx),
                    title_override.or(title).unwrap_or(DEFAULT_THREAD_TITLE)
                );
            });
            cx.read(|cx| {
                let store = ThreadMetadataStore::global(cx);
                let metadata = store.read(cx).entry(thread_id).expect("live metadata");
                assert_eq!(metadata.title.as_deref(), title);
                assert_eq!(metadata.title_override.as_deref(), title_override);
            });
        }
    }

    #[gpui::test]
    async fn test_resume_thread_uses_session_cwd_when_inside_project(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                "subdir": {
                    "file.txt": "hello"
                }
            }),
        )
        .await;
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let connection = CwdCapturingConnection::new();
        let captured_cwd = connection.captured_work_dirs.clone();

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let _conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::new(connection)),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    Some(ExistingSession::ById("session-1".into())),
                    None,
                    Some(PathList::new(&[PathBuf::from("/project/subdir")])),
                    None,
                    None,
                    workspace.downgrade(),
                    project,
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        assert_eq!(
            captured_cwd.lock().as_ref().unwrap(),
            &PathList::new(&[Path::new("/project/subdir")]),
            "Should use session cwd when it's inside the project"
        );
    }

    #[gpui::test]
    async fn test_refusal_handling(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(RefusalAgentConnection), cx).await;

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Do something harmful", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Check that the refusal error is set
        conversation_view.read_with(cx, |thread_view, cx| {
            let state = thread_view.active_thread().unwrap();
            assert!(
                matches!(state.read(cx).thread_error, Some(ThreadError::Refusal)),
                "Expected refusal error to be set"
            );
        });
    }

    #[gpui::test]
    async fn test_connect_failure_transitions_to_load_error(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) = setup_conversation_view(FailingAgentServer, cx).await;

        conversation_view.read_with(cx, |view, cx| {
            let title = view.title(cx);
            assert_eq!(
                title.as_ref(),
                "Error Loading Codex CLI",
                "Tab title should show the agent name with an error prefix"
            );
            match &view.server_state {
                ServerState::LoadError {
                    error: LoadError::Other(msg),
                    ..
                } => {
                    assert!(
                        msg.contains("Invalid gzip header"),
                        "Error callout should contain the underlying extraction error, got: {msg}"
                    );
                }
                other => panic!(
                    "Expected LoadError::Other, got: {}",
                    match other {
                        ServerState::Loading { .. } => "Loading (stuck!)",
                        ServerState::LoadError { .. } => "LoadError (wrong variant)",
                        ServerState::Connected(_) => "Connected",
                    }
                ),
            }
        });
    }

    #[gpui::test]
    async fn test_retry_keeps_the_connection_of_an_active_session(cx: &mut TestAppContext) {
        use std::sync::atomic::Ordering;

        init_test(cx);
        let connection = StubAgentConnection::new()
            .with_supports_load_session(true)
            .with_interrupted_sessions(true);
        let (server, fail) = FlakyAgentServer::new(connection.clone());
        fail.store(false, Ordering::SeqCst);
        let (conversation_view, cx) = setup_conversation_view(server, cx).await;
        // Only a new connection fails from here on.
        fail.store(true, Ordering::SeqCst);

        connection.set_next_load_error(anyhow!("resume failed"));
        conversation_view.update_in(cx, |view, window, cx| view.reset(window, cx));
        cx.run_until_parked();
        conversation_view.update_in(cx, |view, window, cx| {
            assert!(matches!(view.server_state, ServerState::LoadError { .. }));
            view.retry_load(window, cx);
        });
        cx.run_until_parked();
        conversation_view.read_with(cx, |view, _| assert!(view.as_connected().is_some()));
    }

    #[gpui::test]
    async fn test_reconnect_preserves_input_through_failure_and_authentication(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::Ordering;

        init_test(cx);
        let connection = StubAgentConnection::new()
            .with_receipt_submissions(true)
            .with_supports_load_session(true);
        let (server, fail) = FlakyAgentServer::new(connection.clone());
        fail.store(false, Ordering::SeqCst);
        let (conversation_view, cx) = setup_conversation_view(server, cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let previous_view = active_thread(&conversation_view, cx);
        let previous_thread = previous_view.read_with(cx, |view, _| view.thread.clone());
        let session_id = previous_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let receipt = acp_v2::PromptResponse::new("accepted").meta(acp_v2::Meta::from_iter([(
            "evidence".into(),
            json!({"opaque": [null, true]}),
        )]));
        let accepted = connection.defer_next_receipt_response();
        let submission = previous_thread.update(cx, |thread, cx| {
            thread.send(vec!["accepted input".into()], cx)
        });
        accepted.send(Ok(receipt.clone())).expect("pending receipt");
        submission.await.expect("accepted input");
        let _unknown_response = connection.defer_next_receipt_response();
        let unknown = previous_thread.update(cx, |thread, cx| {
            thread.send(vec!["uncertain input".into()], cx)
        });
        assert!(connection.take_receipt_prompt().is_some());
        let queued: Vec<acp_v2::ContentBlock> = serde_json::from_value(json!([
            {"type": "_future", "data": {"nested": [null, true]}, "_meta": {"source": "queue"}}
        ]))
        .expect("opaque queued input");
        previous_view.update_in(cx, |view, window, cx| {
            view.add_to_queue(queued.clone(), vec![], window, cx);
            view.message_editor.update(cx, |editor, cx| {
                editor.set_text("keep this draft", window, cx);
            });
        });
        previous_thread.update(cx, |thread, cx| thread.handle_connection_lost(cx));
        cx.run_until_parked();
        assert!(unknown.await.is_err());
        drop(previous_view);

        fail.store(true, Ordering::SeqCst);
        for _ in 0..2 {
            conversation_view.update_in(cx, |view, window, cx| view.retry_connection(window, cx));
            cx.run_until_parked();
            conversation_view.read_with(cx, |view, _| {
                assert!(matches!(view.server_state, ServerState::LoadError { .. }));
                assert!(view.recovery.is_some());
                assert_eq!(view.root_session_id.as_ref(), Some(&session_id));
            });
        }
        let copy = cx
            .debug_bounds("copy-saved-agent-input")
            .expect("copy while disconnected");
        cx.simulate_click(copy.center(), gpui::Modifiers::default());
        let saved: serde_json::Value = serde_json::from_str(
            &cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
                .expect("saved JSON"),
        )
        .expect("recovery export");
        assert_eq!(
            saved["queued"][0],
            serde_json::to_value(&queued).expect("source")
        );
        assert_eq!(saved["draft"][0]["text"], "keep this draft");
        assert_eq!(
            saved["submissions"][0][1]["Disconnected"]["receipt"],
            serde_json::to_value(&receipt).expect("receipt evidence")
        );
        fail.store(false, Ordering::SeqCst);
        conversation_view.update(cx, |view, cx| {
            view.project
                .read(cx)
                .agent_server_store()
                .clone()
                .update(cx, |_, cx| {
                    cx.emit(project::AgentServersUpdated);
                });
        });
        cx.run_until_parked();
        conversation_view.read_with(cx, |view, _| {
            assert!(matches!(view.server_state, ServerState::LoadError { .. }));
        });

        connection.set_next_load_error(anyhow!(AuthRequired::new()));
        conversation_view.update_in(cx, |view, window, cx| view.retry_connection(window, cx));
        cx.run_until_parked();
        conversation_view.read_with(cx, |view, _| {
            assert!(matches!(
                view.as_connected().expect("authentication gate").auth_state,
                AuthState::Unauthenticated { .. }
            ));
            assert!(view.recovery.is_some());
        });
        assert!(cx.debug_bounds("copy-saved-agent-input").is_some());
        assert!(cx.debug_bounds("saved-input-outcome-unknown").is_some());
        conversation_view.update_in(cx, |view, window, cx| view.reset(window, cx));
        cx.run_until_parked();
        let current_view = active_thread(&conversation_view, cx);
        let current_thread = current_view.read_with(cx, |view, _| view.thread.clone());
        assert_ne!(current_thread, previous_thread);
        current_thread.read_with(cx, |thread, cx| {
            assert_eq!(thread.session_id(), &session_id);
            assert!(!Rc::ptr_eq(
                thread.connection(),
                previous_thread.read(cx).connection()
            ));
            assert_eq!(thread.recoverable_submissions().count(), 0);
            assert!(thread.latest_submission_id().is_none());
        });
        conversation_view.read_with(cx, |view, _| {
            let records = &view.saved_submissions;
            assert_eq!(records.len(), 2);
            assert!(matches!(&records[0].state, acp_thread::SubmissionState::Disconnected { receipt: Some(saved) } if saved == &receipt));
            assert!(matches!(&records[1].state, acp_thread::SubmissionState::Disconnected { receipt: None }));
            assert_eq!(records[0].content.as_ref(), &["accepted input".into()]);
            assert_eq!(records[1].content.as_ref(), &["uncertain input".into()]);
        });
        for _ in 0..2 {
            current_thread.update(cx, |_, cx| cx.emit(AcpThreadEvent::ActivityConfirmedIdle));
            cx.run_until_parked();
            current_view.read_with(cx, |view, cx| {
                assert_eq!(view.message_editor.read(cx).text(cx), "keep this draft");
                assert!(view.thread_error.is_none());
                assert_eq!(view.message_queue.len(), 1);
                assert_eq!(
                    serde_json::to_value(&view.message_queue.first().expect("saved queue").content)
                        .expect("queue"),
                    serde_json::to_value(&queued).expect("original queue"),
                );
            });
        }
        assert!(
            connection.take_receipt_prompt().is_none(),
            "recovery must not send input"
        );
        conversation_view.read_with(cx, |view, _| assert!(view.recovery.is_none()));
        let copy = cx
            .debug_bounds("copy-saved-agent-input")
            .expect("old submissions stay copyable");
        cx.simulate_click(copy.center(), gpui::Modifiers::default());
        let after_reconnect: serde_json::Value = serde_json::from_str(
            &cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
                .expect("saved copies"),
        )
        .expect("JSON export");
        assert_eq!(after_reconnect["submissions"], saved["submissions"]);

        current_thread.update(cx, |thread, cx| {
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("accepted").content(vec!["accepted input".into()]),
                    cx,
                )
                .expect("canonical history does not reconcile saved copies");
            thread.set_draft_prompt(Some(queued.clone()), cx);
        });
        current_view.update_in(cx, |view, window, cx| {
            view.message_editor.update(cx, |editor, cx| {
                editor.set_read_only(true, cx);
                editor.set_source_message(queued.clone(), window, cx);
            });
        });
        current_thread.update(cx, |thread, cx| thread.handle_connection_lost(cx));
        cx.run_until_parked();
        conversation_view.update_in(cx, |view, window, cx| view.retry_connection(window, cx));
        cx.run_until_parked();
        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert!(view.message_editor.read(cx).editor().read(cx).read_only(cx));
            assert_eq!(
                serde_json::to_value(view.thread.read(cx).draft_prompt()).expect("recovered draft"),
                serde_json::to_value(&queued).expect("original source"),
            );
            assert_eq!(view.thread.read(cx).recoverable_submissions().count(), 0);
            assert_eq!(view.message_queue.len(), 1);
        });
        conversation_view.read_with(cx, |view, _| assert_eq!(view.saved_submissions.len(), 2));
        let discard = cx
            .debug_bounds("discard-saved-agent-submissions")
            .expect("discard local copies");
        cx.simulate_click(discard.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        conversation_view.read_with(cx, |view, _| assert!(view.saved_submissions.is_empty()));
        assert!(cx.debug_bounds("copy-saved-agent-input").is_none());
        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert_eq!(
                view.message_queue.len(),
                1,
                "discarding copies leaves the restored queue alone"
            );
            assert!(view.thread.read(cx).draft_prompt().is_some());
        });
        assert!(connection.take_receipt_prompt().is_none());
    }

    #[gpui::test]
    async fn test_reset_ignores_events_from_retained_previous_owner(cx: &mut TestAppContext) {
        init_test(cx);

        for reported_activity in [false, true] {
            let connection = StubAgentConnection::new()
                .with_supports_load_session(true)
                .with_receipt_submissions(reported_activity);
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(connection), cx).await;
            let previous_view = active_thread(&conversation_view, cx);
            let previous_thread = previous_view.read_with(cx, |view, _| view.thread.clone());
            conversation_view.update_in(cx, |view, window, cx| view.reset(window, cx));
            cx.run_until_parked();

            let current_view = active_thread(&conversation_view, cx);
            let current_thread = current_view.read_with(cx, |view, _| view.thread.clone());
            assert_ne!(previous_thread, current_thread);
            assert_eq!(
                previous_thread.read_with(cx, |thread, _| thread.session_id().clone()),
                current_thread.read_with(cx, |thread, _| thread.session_id().clone()),
            );
            current_view.update_in(cx, |view, window, cx| {
                view.add_to_queue(vec!["queued for replacement".into()], vec![], window, cx);
                view.message_editor.update(cx, |editor, cx| {
                    editor.set_text("replacement draft", window, cx);
                });
            });

            for event in [
                AcpThreadEvent::LoadError(LoadError::Other("previous owner exited".into())),
                AcpThreadEvent::ActivityConfirmedIdle,
                AcpThreadEvent::Stopped {
                    activity_generation: previous_thread
                        .read_with(cx, |thread, _| thread.activity_generation()),
                    activity_duration: None,
                    stop_reason: Some(acp_v2::StopReason::EndTurn),
                },
            ] {
                previous_thread.update(cx, |_, cx| cx.emit(event));
                cx.run_until_parked();
                conversation_view.read_with(cx, |view, cx| {
                    let current = view
                        .root_thread_view()
                        .expect("previous owner events must not replace the current connection");
                    assert_eq!(current, current_view);
                    assert_eq!(current.read(cx).thread, current_thread);
                });
                current_view.read_with(cx, |view, cx| {
                    assert_eq!(
                        view.message_queue.len(),
                        1,
                        "previous owner events must not drain the current queue"
                    );
                    assert_eq!(view.message_editor.read(cx).text(cx), "replacement draft");
                    assert!(view.current_submission.is_none());
                });
                assert!(
                    current_thread
                        .read_with(cx, |thread, _| thread.latest_submission_id().is_none())
                );
            }

            current_thread.update(cx, |_, cx| cx.emit(AcpThreadEvent::ActivityConfirmedIdle));
            cx.run_until_parked();
            current_view.read_with(cx, |view, _| {
                assert!(view.message_queue.is_empty());
                assert!(view.current_submission.is_some());
            });
            current_thread.update(cx, |_, cx| {
                cx.emit(AcpThreadEvent::LoadError(LoadError::Other(
                    "current owner exited".into(),
                )));
            });
            cx.run_until_parked();
            conversation_view.read_with(cx, |view, _| {
                assert!(matches!(view.server_state, ServerState::LoadError { .. }));
            });
            drop(previous_view);
        }
    }

    #[gpui::test]
    async fn test_reset_preserves_session_id_after_load_error(cx: &mut TestAppContext) {
        use crate::thread_metadata_store::{ThreadId, ThreadMetadata};
        use chrono::Utc;
        use project::{AgentId as ProjectAgentId, WorktreePaths};
        use std::sync::atomic::Ordering;

        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        // Simulate a previous run that persisted metadata for this session.
        let resume_session_id = acp_v2::SessionId::new("persistent-session");
        let stored_title: SharedString = "Persistent chat".into();
        cx.update(|_window, cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                store.save(
                    ThreadMetadata {
                        thread_id: ThreadId::new(),
                        session_id: Some(resume_session_id.clone()),
                        agent_id: ProjectAgentId::new("Flaky"),
                        title: Some(stored_title.clone()),
                        title_override: None,
                        updated_at: Utc::now(),
                        created_at: Some(Utc::now()),
                        interacted_at: None,
                        worktree_paths: WorktreePaths::from_folder_paths(&PathList::default()),
                        remote_connection: None,
                        archived: false,
                    },
                    cx,
                );
            });
        });

        let connection = StubAgentConnection::new().with_supports_load_session(true);
        let (server, fail) = FlakyAgentServer::new(connection);

        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(server),
                    connection_store,
                    Agent::Custom { id: "Flaky".into() },
                    Some(ExistingSession::ById(resume_session_id.clone())),
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project.clone(),
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        // The first connect() fails, so we land in LoadError.
        conversation_view.read_with(cx, |view, _cx| {
            assert!(
                matches!(view.server_state, ServerState::LoadError { .. }),
                "expected LoadError after failed initial connect"
            );
            assert_eq!(
                view.root_session_id.as_ref(),
                Some(&resume_session_id),
                "root_session_id should still hold the original id while in LoadError"
            );
        });

        // Now let the agent come online and emit AgentServersUpdated. This is
        // the moment the bug would have stomped on root_session_id.
        fail.store(false, Ordering::SeqCst);
        project.update(cx, |project, cx| {
            project
                .agent_server_store()
                .update(cx, |_store, cx| cx.emit(project::AgentServersUpdated));
        });
        cx.run_until_parked();

        // The retry should have resumed the ORIGINAL session, not created a
        // brand-new one.
        conversation_view.read_with(cx, |view, cx| {
            let connected = view
                .as_connected()
                .expect("should be Connected after flaky server comes online");
            let active_id = connected
                .active_id
                .as_ref()
                .expect("Connected state should have an active_id");
            assert_eq!(
                active_id, &resume_session_id,
                "reset() must resume the original session id, not call new_session()"
            );
            let active_thread = view
                .active_thread()
                .expect("should have an active thread view");
            let thread_session = active_thread.read(cx).thread.read(cx).session_id().clone();
            assert_eq!(
                thread_session, resume_session_id,
                "the live AcpThread should hold the resumed session id"
            );
        });
    }

    #[gpui::test]
    async fn test_pending_selections_survive_connection_retry(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new().with_supports_load_session(true);
        let (server, fail) = FlakyAgentServer::new(connection);
        let (conversation_view, cx) = setup_conversation_view(server, cx).await;

        conversation_view.update_in(cx, |view, window, cx| {
            assert!(matches!(view.server_state, ServerState::LoadError { .. }));
            assert!(!view.has_pending_selections());
            view.insert_selection(
                AgentContextSelection::Terminal(vec!["first selection".into()]),
                window,
                cx,
            );
            view.retry_connection(window, cx);
            assert!(matches!(view.server_state, ServerState::Loading { .. }));
            view.insert_selection(
                AgentContextSelection::Terminal(vec!["second selection".into()]),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        conversation_view.read_with(cx, |view, _cx| {
            assert!(matches!(view.server_state, ServerState::LoadError { .. }));
            assert!(view.active_thread().is_none());
            assert!(view.has_pending_selections());
        });

        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        conversation_view.update_in(cx, |view, window, cx| view.retry_connection(window, cx));
        cx.run_until_parked();

        conversation_view.read_with(cx, |view, cx| {
            assert!(!view.has_pending_selections());
            let active = view.active_thread().expect("expected a thread after retry");
            assert!(active.read(cx).thread.read(cx).entries().is_empty());
        });
        let editor = message_editor(&conversation_view, cx);
        let (contents, _) = editor
            .update(cx, |editor, cx| editor.contents(true, cx))
            .await
            .expect("pending selections must resolve after retry");
        let [
            acp_v2::ContentBlock::Resource(first),
            acp_v2::ContentBlock::Text(separator),
            acp_v2::ContentBlock::Resource(second),
        ] = contents.as_slice()
        else {
            panic!("expected exactly two resolved selections, got {contents:?}");
        };
        assert_eq!(separator.text, " ");
        for (selection, expected) in [(first, "first selection"), (second, "second selection")] {
            let acp_v2::EmbeddedResourceResource::TextResourceContents(selection) =
                &selection.resource
            else {
                panic!("expected selected text");
            };
            assert_eq!(selection.text, expected);
        }

        editor.update_in(cx, |editor, window, cx| editor.clear(window, cx));
        conversation_view.update_in(cx, |view, window, cx| view.retry_connection(window, cx));
        cx.run_until_parked();

        let (contents, _) = message_editor(&conversation_view, cx)
            .update(cx, |editor, cx| editor.contents(true, cx))
            .await
            .expect("message contents must resolve after another retry");
        assert!(contents.is_empty(), "delivered selections must not replay");
    }

    #[gpui::test]
    async fn auth_preflight_preserves_pending_start_and_leaves_open_thread_alone(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        for sign_in_in_zed in [false, true] {
            let mut connection = AuthGatedAgentConnection::new();
            let signed_out = acp_v2::AuthStatusResponse::new(acp_v2::AuthState::Unauthenticated);
            let (mut reports, receiver) = watch::channel(Some(signed_out.clone()));
            connection.auth_status = Some(receiver);
            let initial_content = AgentInitialContent::ContentBlock {
                blocks: vec!["keep my draft".into()],
                auto_submit: false,
            };
            let (view, cx) = setup_conversation_view_with_initial_content(
                StubAgentServer::new(connection.clone()),
                initial_content,
                cx,
            )
            .await;
            assert_eq!(*connection.new_session_calls.lock(), 0);
            assert!(view.read_with(cx, |view, _| view.has_auth_methods()));

            if sign_in_in_zed {
                // A terminal login need not result in a notification.
                view.update_in(cx, |view, window, cx| {
                    view.authenticate(AuthGatedAgentConnection::AUTH_METHOD_ID.into(), window, cx)
                });
            } else {
                *connection.authenticated.lock() = true;
                reports
                    .send(Some(acp_v2::AuthStatusResponse::new(
                        acp_v2::AuthState::Authenticated,
                    )))
                    .expect("report login");
            }
            cx.run_until_parked();
            let thread = active_thread(&view, cx);
            reports.send(Some(signed_out)).expect("report sign-out");
            cx.run_until_parked();
            assert_eq!(active_thread(&view, cx), thread);
            assert_eq!(
                message_editor(&view, cx).read_with(cx, |editor, cx| editor.text(cx)),
                "keep my draft"
            );
            assert!(view.read_with(cx, |view, _| {
                view.as_connected().expect("open thread").auth_state.is_ok()
            }));
            assert_eq!(*connection.new_session_calls.lock(), 1);
        }
    }

    #[gpui::test]
    async fn auth_preflight_times_out_and_does_not_override_auth_required(cx: &mut TestAppContext) {
        init_test(cx);
        let mut connection = AuthGatedAgentConnection::new();
        let (mut reports, receiver) = watch::channel(None);
        connection.auth_status = Some(receiver);
        let (view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        assert_eq!(*connection.new_session_calls.lock(), 0);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        // session/new, not the optional probe, knows whether it was allowed.
        reports
            .send(Some(acp_v2::AuthStatusResponse::new(
                acp_v2::AuthState::Authenticated,
            )))
            .expect("late reply");
        cx.run_until_parked();
        assert_eq!(*connection.new_session_calls.lock(), 1);
        view.read_with(cx, |view, cx| {
            let AuthState::Unauthenticated {
                description: Some(description),
                ..
            } = &view.as_connected().expect("auth callout").auth_state
            else {
                panic!("expected sign-in")
            };
            assert_eq!(description.read(cx).source(), "Sign in to continue");
        });
        reports
            .send(Some(acp_v2::AuthStatusResponse::new(
                acp_v2::AuthState::Unauthenticated,
            )))
            .expect("previous login expired");
        view.update_in(cx, |view, window, cx| {
            view.authenticate(AuthGatedAgentConnection::AUTH_METHOD_ID.into(), window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            *connection.new_session_calls.lock(),
            2,
            "a stale snapshot must not prevent retry after sign-in"
        );
        assert!(view.read_with(cx, |view, _| view.active_thread().is_some()));
    }

    #[gpui::test]
    async fn v2_sign_in_and_thread_errors_keep_markdown_punctuation(cx: &mut TestAppContext) {
        init_test(cx);
        let mut connection = AuthGatedAgentConnection::new();
        connection.error_source = AuthErrorSource::V2;
        let (view, cx) = setup_conversation_view(StubAgentServer::new(connection), cx).await;

        let assert_literal = |document: &Markdown, message: &str| {
            let parsed = document.parsed_markdown_snapshot();
            assert!(parsed.source().contains(message));
            assert_eq!(
                parsed.events().as_ref(),
                &[(
                    0..parsed.source().len(),
                    markdown::parser::MarkdownEvent::Text
                )]
            );
        };
        let message = "Check [credentials](_keys_) for **this account**";
        view.update(cx, |view, cx| {
            view.authentication_failed(
                anyhow!(agent_client_protocol::Error::new(-32603, message)),
                cx,
            );
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let AuthState::Unauthenticated {
                description: Some(description),
                ..
            } = &view.as_connected().expect("connected").auth_state
            else {
                panic!("expected sign-in error");
            };
            assert_literal(description.read(cx), message);
        });

        view.update_in(cx, |view, window, cx| {
            view.authenticate(AuthGatedAgentConnection::AUTH_METHOD_ID.into(), window, cx);
        });
        cx.run_until_parked();
        let thread = active_thread(&view, cx);
        for message in ["Failed to read `_draft_.md`", "Could not open [file](path)"] {
            let document = thread.update_in(cx, |view, window, cx| {
                view.handle_thread_error(
                    anyhow!(agent_client_protocol::Error::new(-32603, message)),
                    cx,
                );
                view.render_thread_error(window, cx).expect("error callout");
                view.thread_error_markdown.clone().expect("error document")
            });
            cx.run_until_parked();
            document.read_with(cx, |document, _| assert_literal(document, message));
        }
    }

    #[gpui::test]
    async fn test_auth_required_on_initial_connect(cx: &mut TestAppContext) {
        init_test(cx);

        for error_source in [
            AuthErrorSource::Marker,
            AuthErrorSource::Sdk,
            AuthErrorSource::V2,
        ] {
            assert_auth_required_on_initial_connect(error_source, cx).await;
        }
    }

    async fn assert_auth_required_on_initial_connect(
        error_source: AuthErrorSource,
        cx: &mut TestAppContext,
    ) {
        let mut connection = AuthGatedAgentConnection::new();
        connection.error_source = error_source;
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        // When new_session returns AuthRequired, the server should transition
        // to Connected + Unauthenticated rather than getting stuck in Loading.
        conversation_view.read_with(cx, |view, cx| {
            let connected = view
                .as_connected()
                .expect("Should be in Connected state even though auth is required");
            assert!(view.has_auth_methods());
            assert_eq!(
                connected.connection.auth_methods(),
                connection.auth_methods()
            );
            let [unknown, agent, terminal] = connected.connection.auth_methods() else {
                panic!("expected the complete mixed authentication advertisement");
            };
            assert!(matches!(unknown, acp_v2::AuthMethod::Other(_)));
            assert_eq!(
                serde_json::to_value(unknown).expect("unknown auth method must serialize"),
                json!({
                    "type": "_future_login",
                    "methodId": AuthGatedAgentConnection::OTHER_AUTH_METHOD_ID,
                    "name": "Future Login",
                    "description": "Not supported by this client",
                    "_meta": {
                        "terminal-auth": {"command": "must-not-run", "args": ["login"]}
                    },
                    "args": ["must-not-run"],
                    "details": {"nested": [1, {"preserve": true}]}
                })
            );
            assert_eq!(
                agent.method_id(),
                &acp_v2::AuthMethodId::new(AuthGatedAgentConnection::AUTH_METHOD_ID)
            );
            assert_eq!(agent.name(), "Test Login");
            assert_eq!(agent.description(), Some("Sign in with the test provider"));
            assert_eq!(
                agent.meta().and_then(|meta| meta.get("fixture")),
                Some(&json!({"nested": ["retain", 7]}))
            );
            assert_eq!(terminal.name(), "Terminal Login");
            assert_eq!(
                connected
                    .connection
                    .auth_methods()
                    .iter()
                    .filter(|method| acp_thread::auth_methods::is_supported(method))
                    .map(|method| method.method_id().clone())
                    .collect::<Vec<_>>(),
                vec![
                    acp_v2::AuthMethodId::new(AuthGatedAgentConnection::AUTH_METHOD_ID),
                    acp_v2::AuthMethodId::new(AuthGatedAgentConnection::TERMINAL_AUTH_METHOD_ID),
                ]
            );
            let AuthState::Unauthenticated {
                description,
                pending_auth_method,
            } = &connected.auth_state
            else {
                panic!("Auth state should be Unauthenticated");
            };
            let description = description.as_ref().expect("custom auth message").read(cx);
            assert_eq!(description.source(), "Sign in to continue");
            assert_eq!(
                description.options().parse_links_only,
                matches!(error_source, AuthErrorSource::V2)
            );
            assert!(pending_auth_method.is_none());
            assert!(
                !view.supports_logout(),
                "Logout should be hidden while unauthenticated"
            );
            assert!(
                connected.active_id.is_none(),
                "There should be no active thread since no session was created"
            );
            assert!(
                !view.active_thread_renders_request_elicitations(),
                "request elicitations should render outside ThreadView when no thread exists"
            );
            assert!(
                connected.threads.is_empty(),
                "There should be no threads since no session was created"
            );
        });

        conversation_view.read_with(cx, |view, _cx| {
            assert!(
                view.active_thread().is_none(),
                "active_thread() should be None when unauthenticated without a session"
            );
        });

        let selection_text = "selected before authentication";
        conversation_view.update_in(cx, |view, window, cx| {
            assert!(!view.has_pending_selections());
            let buffer = view.project.update(cx, |project, cx| {
                project.create_local_buffer(selection_text, None, false, cx)
            });
            let range = buffer.read(cx).anchor_before(0)
                ..buffer.read(cx).anchor_after(selection_text.len());
            view.insert_selection(
                AgentContextSelection::Editor(vec![(buffer, range)]),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        conversation_view.read_with(cx, |view, _cx| {
            assert!(view.active_thread().is_none());
            assert!(view.has_pending_selections());
        });

        for method_id in [
            AuthGatedAgentConnection::OTHER_AUTH_METHOD_ID,
            "unadvertised:login",
        ] {
            conversation_view.update_in(cx, |view, window, cx| {
                view.authenticate(acp_v2::AuthMethodId::new(method_id), window, cx);
                assert!(view.auth_task.is_none());
                assert!(matches!(
                    &view
                        .as_connected()
                        .expect("connection must remain")
                        .auth_state,
                    AuthState::Unauthenticated {
                        pending_auth_method: None,
                        ..
                    }
                ));
            });
        }
        cx.run_until_parked();
        assert!(connection.authenticate_calls.lock().is_empty());
        assert!(connection.terminal_auth_calls.lock().is_empty());
        assert!(!*connection.authenticated.lock());
        conversation_view.read_with(cx, |view, _cx| {
            assert!(view.active_thread().is_none());
            assert!(view.has_pending_selections());
        });

        // Authenticate using the real authenticate flow on ConnectionView.
        // This calls connection.authenticate(), which flips the internal flag,
        // then on success triggers reset() -> new_session() which now succeeds.
        conversation_view.update_in(cx, |view, window, cx| {
            let method_id = acp_v2::AuthMethodId::new(AuthGatedAgentConnection::AUTH_METHOD_ID);
            view.authenticate(method_id.clone(), window, cx);
            let AuthState::Unauthenticated {
                pending_auth_method,
                ..
            } = &view
                .as_connected()
                .expect("connection must remain")
                .auth_state
            else {
                panic!("authentication should be pending before reset");
            };
            assert_eq!(pending_auth_method.as_ref(), Some(&method_id));
            assert!(view.auth_task.is_some());
        });
        cx.run_until_parked();
        assert_eq!(
            *connection.authenticate_calls.lock(),
            vec![acp_v2::AuthMethodId::new(
                AuthGatedAgentConnection::AUTH_METHOD_ID
            )]
        );
        assert_eq!(
            *connection.terminal_auth_calls.lock(),
            vec![acp_v2::AuthMethodId::new(
                AuthGatedAgentConnection::AUTH_METHOD_ID
            )]
        );

        // After auth, the server should have an active thread in the Ok state.
        conversation_view.read_with(cx, |view, cx| {
            let connected = view
                .as_connected()
                .expect("Should still be in Connected state after auth");
            assert_eq!(
                connected.connection.auth_methods(),
                connection.auth_methods()
            );
            assert!(connected.auth_state.is_ok(), "Auth state should be Ok");
            assert!(
                view.supports_logout(),
                "Logout should be available after authentication"
            );
            assert!(
                connected.active_id.is_some(),
                "There should be an active thread after successful auth"
            );
            assert!(
                view.active_thread_renders_request_elicitations(),
                "request elicitations should render inside ThreadView while authenticated"
            );
            assert_eq!(
                connected.threads.len(),
                1,
                "There should be exactly one thread"
            );

            let active = view
                .active_thread()
                .expect("active_thread() should return the new thread");
            if matches!(error_source, AuthErrorSource::V2) {
                assert_eq!(active.read(cx).agent_display_name, "Test Login Agent");
            }
            assert!(
                active.read(cx).thread_error.is_none(),
                "The new thread should have no errors"
            );
            assert!(!view.has_pending_selections());
            assert!(active.read(cx).thread.read(cx).entries().is_empty());
        });

        let (contents, _) = message_editor(&conversation_view, cx)
            .update(cx, |editor, cx| editor.contents(true, cx))
            .await
            .expect("pending selection must resolve after authentication");
        let [acp_v2::ContentBlock::Resource(selection)] = contents.as_slice() else {
            panic!("expected one resolved selection, got {contents:?}");
        };
        let acp_v2::EmbeddedResourceResource::TextResourceContents(selection) = &selection.resource
        else {
            panic!("expected selected text");
        };
        assert_eq!(selection.text, selection_text);

        conversation_view.update_in(cx, |view, window, cx| view.logout(window, cx));
        cx.run_until_parked();

        conversation_view.read_with(cx, |view, _cx| {
            let connected = view
                .as_connected()
                .expect("Should still be in Connected state after logout");
            assert!(
                !connected.auth_state.is_ok(),
                "Auth state should be Unauthenticated after logout"
            );
            assert!(
                !view.supports_logout(),
                "Logout should be hidden after logout"
            );
            assert!(
                view.active_thread().is_some(),
                "The existing thread should still exist after logout"
            );
            assert!(
                !view.active_thread_renders_request_elicitations(),
                "Unauthenticated auth UI should render request elicitations outside ThreadView"
            );
        });
    }

    #[gpui::test]
    async fn test_auth_unavailable_without_supported_methods(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = AuthGatedAgentConnection::new();
        let unsupported_methods = connection
            .auth_methods()
            .iter()
            .filter(|method| !acp_thread::auth_methods::is_supported(method))
            .cloned()
            .collect::<Vec<_>>();
        for auth_methods in [unsupported_methods, Vec::new()] {
            let mut connection = connection.clone();
            connection.auth_methods = auth_methods;
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
            conversation_view.update_in(cx, |view, window, cx| {
                assert!(!view.has_auth_methods());
                assert!(!view.supports_logout());
                assert_eq!(
                    view.as_connected()
                        .expect("auth-required connection must remain")
                        .connection
                        .auth_methods(),
                    connection.auth_methods()
                );
                view.authenticate(
                    acp_v2::AuthMethodId::new(AuthGatedAgentConnection::OTHER_AUTH_METHOD_ID),
                    window,
                    cx,
                );
                assert!(view.auth_task.is_none());
                assert!(matches!(
                    &view
                        .as_connected()
                        .expect("connection must remain")
                        .auth_state,
                    AuthState::Unauthenticated {
                        pending_auth_method: None,
                        ..
                    }
                ));
            });
            cx.run_until_parked();
            assert!(connection.authenticate_calls.lock().is_empty());
            assert!(connection.terminal_auth_calls.lock().is_empty());
        }
    }

    #[gpui::test]
    async fn test_notification_for_tool_authorization(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("1");
        let tool_call =
            acp_v1::ToolCall::new(acp_v1::ToolCallId::new(tool_call_id.0.clone()), "Label")
                .kind(acp_v1::ToolKind::Edit)
                .content(vec!["hi".into()]);
        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id,
                PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
                    "1",
                    "Allow",
                    acp_v2::PermissionOptionKind::AllowOnce,
                )]),
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        cx.deactivate_window();

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        assert!(!cx.delivered_system_notifications().is_empty());
    }

    #[gpui::test]
    async fn test_permission_notification_rearms_after_authorization(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("1");
        let tool_call =
            acp_v1::ToolCall::new(acp_v1::ToolCallId::new(tool_call_id.0.clone()), "Label")
                .kind(acp_v1::ToolKind::Edit)
                .content(vec!["hi".into()]);
        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id,
                PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
                    "1",
                    "Allow",
                    acp_v2::PermissionOptionKind::AllowOnce,
                )]),
            )]));
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        cx.deactivate_window();
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("Run tool", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        assert_eq!(cx.delivered_system_notifications().len(), 1);
        let request_id = thread.read_with(cx, |thread, _| {
            thread
                .pending_permission_requests()
                .next()
                .expect("tool should require authorization")
                .id
        });
        thread.update(cx, |thread, cx| {
            thread.sync_local_action_state(cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications().len(), 1);

        thread.update(cx, |thread, cx| {
            thread.cancel_permission_request(request_id, cx);
            thread.sync_local_action_state(cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications().len(), 1);
        assert!(
            !cx.delivered_system_notifications()[0]
                .body
                .contains("Waiting for tool confirmation"),
            "the old permission notification should not suppress completion"
        );
    }

    #[gpui::test]
    async fn test_elicitation_notification_rearms_after_response(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        cx.deactivate_window();
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("Ask me", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        let elicitation_id = thread.update(cx, |thread, cx| {
            let (id, task) = thread
                .request_elicitation_with_id(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id.clone()),
                            acp_v2::ElicitationSchema::new().string("name", true),
                        ),
                        "Provide a name",
                    ),
                    cx,
                )
                .expect("elicitation should be accepted");
            task.detach();
            thread.sync_local_action_state(cx);
            id
        });
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications().len(), 1);

        thread.update(cx, |thread, cx| {
            thread.sync_local_action_state(cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications().len(), 1);

        thread.update(cx, |thread, cx| {
            thread.cancel_elicitation(&elicitation_id, cx);
            thread.sync_local_action_state(cx);
        });
        cx.run_until_parked();
        assert!(cx.delivered_system_notifications().is_empty());

        connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
        cx.run_until_parked();
        assert_eq!(cx.delivered_system_notifications().len(), 1);
    }

    #[gpui::test]
    async fn test_notification_when_panel_hidden(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;

        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        // Window is active (don't deactivate), but panel will be hidden
        // Note: In the test environment, the panel is not actually added to the dock,
        // so is_agent_panel_hidden will return true

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Should show notification because window is active but panel is hidden
        assert!(
            !cx.delivered_system_notifications().is_empty(),
            "Expected notification when panel is hidden"
        );
    }

    #[gpui::test]
    async fn test_notification_still_works_when_window_inactive(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        // Deactivate window - should show notification regardless of setting
        cx.deactivate_window();

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Should still show notification when window is inactive (existing behavior)
        assert!(
            !cx.delivered_system_notifications().is_empty(),
            "Expected notification when window is inactive"
        );
    }

    #[gpui::test]
    async fn test_notification_when_different_conversation_is_active_in_visible_panel(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn Fs>::set_global(fs.clone(), cx);
        });

        let project = Project::test(fs, [], cx).await;
        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace_handle
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);

        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| crate::AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<crate::AgentPanel>(window, cx);
            panel
        });

        cx.run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::default_response()),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert!(crate::AgentPanel::is_visible(&workspace, cx));
            assert!(panel.active_conversation_view().is_some());
        });

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::default_response()),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    None,
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project.clone(),
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        panel.read_with(cx, |panel, _cx| {
            assert_ne!(
                panel
                    .active_conversation_view()
                    .map(|view| view.entity_id()),
                Some(conversation_view.entity_id()),
                "The visible panel should still be showing a different conversation"
            );
        });

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        assert!(
            !cx.delivered_system_notifications().is_empty(),
            "Expected notification when a different conversation is active in the visible panel"
        );
    }

    #[gpui::test]
    async fn test_no_notification_when_sidebar_open_but_different_thread_focused(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn Fs>::set_global(fs.clone(), cx);
        });

        let project = Project::test(fs, [], cx).await;
        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace_handle
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);
        register_test_sidebar(true, cx);

        // Open the sidebar so that sidebar_open() returns true.
        multi_workspace_handle
            .update(cx, |mw, _window, cx| {
                mw.open_sidebar(cx);
            })
            .unwrap();

        cx.run_until_parked();

        assert!(
            multi_workspace_handle
                .read_with(cx, |mw, _cx| mw.sidebar_open())
                .unwrap(),
            "Sidebar should be open"
        );

        // Create a conversation view that is NOT the active one in the panel.
        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::default_response()),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    None,
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project.clone(),
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        assert!(
            cx.delivered_system_notifications().is_empty(),
            "Expected no notification when the sidebar is open, even if focused on another thread"
        );
    }

    #[gpui::test]
    async fn test_notification_when_sidebar_open_but_thread_list_hidden(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn Fs>::set_global(fs.clone(), cx);
        });

        let project = Project::test(fs, [], cx).await;
        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace_handle
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);
        register_test_sidebar(false, cx);
        multi_workspace_handle
            .update(cx, |mw, _window, cx| {
                mw.open_sidebar(cx);
            })
            .unwrap();
        cx.run_until_parked();

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::default_response()),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    None,
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project.clone(),
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        assert!(
            !cx.delivered_system_notifications().is_empty(),
            "Expected notification when the sidebar is open but the thread list is hidden"
        );
    }

    #[gpui::test]
    async fn test_notification_dismissed_when_sidebar_opens(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());

        cx.update(|cx| {
            cx.update_flags(true, vec!["agent-v2".to_string()]);
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn Fs>::set_global(fs.clone(), cx);
        });

        let project = Project::test(fs, [], cx).await;
        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace_handle
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);
        register_test_sidebar(true, cx);

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::default_response()),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    None,
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project.clone(),
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        assert_eq!(
            cx.delivered_system_notifications().len(),
            1,
            "Expected a notification while the thread is not visible"
        );

        multi_workspace_handle
            .update(cx, |mw, _window, cx| {
                mw.open_sidebar(cx);
            })
            .unwrap();

        cx.run_until_parked();

        assert_eq!(
            cx.delivered_system_notifications().len(),
            0,
            "Notification should auto-dismiss when the sidebar opens and makes the thread visible"
        );
    }

    #[gpui::test]
    async fn test_notification_when_workspace_is_background_in_multi_workspace(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        // Enable multi-workspace feature flag and init globals needed by AgentPanel
        let fs = FakeFs::new(cx.executor());

        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            <dyn Fs>::set_global(fs.clone(), cx);
        });

        let project1 = Project::test(fs.clone(), [], cx).await;

        // Create a MultiWorkspace window with one workspace
        let multi_workspace_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project1.clone(), window, cx));

        // Get workspace 1 (the initial workspace)
        let workspace1 = multi_workspace_handle
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        let cx = &mut VisualTestContext::from_window(multi_workspace_handle.into(), cx);

        let panel = workspace1.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| crate::AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);

            // Open the dock and activate the agent panel so it's visible
            workspace.focus_panel::<crate::AgentPanel>(window, cx);
            panel
        });

        cx.run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            panel.open_external_thread_with_server(
                Rc::new(StubAgentServer::new(
                    RestoredAvailableCommandsConnection::default(),
                )),
                window,
                cx,
            );
        });

        cx.run_until_parked();

        cx.read(|cx| {
            assert!(
                crate::AgentPanel::is_visible(&workspace1, cx),
                "AgentPanel should be visible in workspace1's dock"
            );
        });

        // Set up thread view in workspace 1
        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project1.clone(), cx)));

        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::new(
                        RestoredAvailableCommandsConnection::default(),
                    )),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    None,
                    None,
                    None,
                    None,
                    None,
                    workspace1.downgrade(),
                    project1.clone(),
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        let root_session_id = conversation_view
            .read_with(cx, |view, cx| {
                view.root_thread_view()
                    .map(|thread| thread.read(cx).thread.read(cx).session_id().clone())
            })
            .expect("Conversation view should have a root thread");

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        // Create a second workspace and switch to it.
        // This makes workspace1 the "background" workspace.
        let project2 = Project::test(fs, [], cx).await;
        multi_workspace_handle
            .update(cx, |mw, window, cx| {
                mw.test_add_workspace(project2, window, cx);
            })
            .unwrap();

        cx.run_until_parked();

        // Verify workspace1 is no longer the active workspace
        multi_workspace_handle
            .read_with(cx, |mw, _cx| {
                assert_ne!(mw.workspace(), &workspace1);
            })
            .unwrap();

        // Window is active, agent panel is visible in workspace1, but workspace1
        // is in the background. The notification should show because the user
        // can't actually see the agent panel.
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        assert!(
            !cx.delivered_system_notifications().is_empty(),
            "Expected notification when workspace is in background within MultiWorkspace"
        );

        // Also verify: clicking "View Panel" should switch to workspace1.
        cx.simulate_system_notification_response(gpui::SystemNotificationResponse {
            tag: cx.delivered_system_notifications()[0].tag.clone(),
            action_id: None,
        });

        cx.run_until_parked();

        multi_workspace_handle
            .read_with(cx, |mw, _cx| {
                assert_eq!(
                    mw.workspace(),
                    &workspace1,
                    "Expected workspace1 to become the active workspace after accepting notification"
                );
            })
            .unwrap();

        panel.read_with(cx, |panel, cx| {
            let active_session_id = panel
                .active_agent_thread(cx)
                .map(|thread| thread.read(cx).session_id().clone());
            assert_eq!(
                active_session_id,
                Some(root_session_id),
                "Expected accepting the notification to load the notified thread in AgentPanel"
            );
        });
    }

    #[gpui::test]
    async fn test_notification_uses_renamed_title_when_agent_cannot_set_title(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let connection = StubAgentConnection::new().with_supports_set_title(false);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::SessionInfoUpdate(
            acp_v1::SessionInfoUpdate::new().title("Agent Title"),
        )]);
        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        let first_notification = cx
            .delivered_system_notifications()
            .into_iter()
            .next()
            .expect("Expected a notification for the first turn");
        let first_notification_title = first_notification.title;
        assert_eq!(first_notification_title.as_ref(), "Agent Title");
        conversation_view.update(cx, |view, cx| {
            view.dismiss_notifications(cx);
        });
        cx.run_until_parked();

        let title_editor = active_thread(&conversation_view, cx)
            .read_with(cx, |view, _cx| view.title_editor.clone());
        cx.focus(&title_editor);
        cx.dispatch_action(editor::actions::SelectAll);
        cx.simulate_input("Renamed Title");
        cx.run_until_parked();

        let thread_id = conversation_view.read_with(cx, |view, _cx| view.thread_id);
        let title_override = cx.read(|cx| {
            ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(thread_id)
                .and_then(|metadata| metadata.title_override.clone())
        });
        assert_eq!(
            title_override,
            Some("Renamed Title".into()),
            "The rename should be persisted as a title override"
        );

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _cx| view.thread.clone());
        thread.read_with(cx, |thread, _cx| {
            assert_eq!(
                thread.title(),
                Some("Agent Title".into()),
                "The agent can't be told about the rename, so its thread keeps the agent's title"
            );
        });

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Done".into()),
        )]);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Next", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        let notification_title = cx
            .delivered_system_notifications()
            .into_iter()
            .next()
            .expect("Expected a notification for the second turn")
            .title;
        assert_eq!(notification_title.as_ref(), "Renamed Title");
    }

    #[gpui::test]
    async fn test_notification_respects_never_setting(cx: &mut TestAppContext) {
        init_test(cx);

        // Set notify_when_agent_waiting to Never
        cx.update(|cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        // Window is active

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Should NOT show notification because notify_when_agent_waiting is Never
        assert!(
            cx.delivered_system_notifications().is_empty(),
            "Expected no notification when notify_when_agent_waiting is Never"
        );
    }

    #[gpui::test]
    async fn test_notification_closed_when_thread_view_dropped(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;

        let weak_view = conversation_view.downgrade();

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        cx.deactivate_window();

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Verify notification is shown
        assert!(
            !cx.delivered_system_notifications().is_empty(),
            "Expected notification to be shown"
        );

        // Drop the thread view (simulating navigation to a new thread)
        drop(conversation_view);
        drop(message_editor);
        // Trigger an update to flush effects, which will call release_dropped_entities
        cx.update(|_window, _cx| {});
        cx.run_until_parked();

        // Verify the entity was actually released
        assert!(
            !weak_view.is_upgradable(),
            "Thread view entity should be released after dropping"
        );

        // The notification should be automatically closed via on_release
        assert!(
            cx.delivered_system_notifications().is_empty(),
            "Notification should be closed when thread view is dropped"
        );
    }

    async fn setup_conversation_view(
        agent: impl AgentServer + 'static,
        cx: &mut TestAppContext,
    ) -> (Entity<ConversationView>, &mut VisualTestContext) {
        setup_conversation_view_with_initial_content_opt(agent, None, cx).await
    }

    fn png_image() -> acp_v1::ContentBlock {
        acp_v1::ContentBlock::Image(acp_v1::ImageContent::new(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==",
            "image/png",
        ))
    }

    async fn setup_full_size_conversation_and_send<'a>(
        connection: StubAgentConnection,
        prompt: &str,
        cx: &'a mut TestAppContext,
    ) -> (Entity<ConversationView>, &'a mut VisualTestContext) {
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw(prompt, cx))
            .await
            .expect("prompt should succeed");
        cx.run_until_parked();
        (conversation_view, cx)
    }

    #[gpui::test]
    async fn test_selection_query_after_streaming_hides_clicked_syntax(cx: &mut TestAppContext) {
        use gpui::Focusable as _;

        init_test(cx);

        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let workspace = conversation_view.read_with(cx, |view, _| view.workspace.clone());
        let editor_pane = workspace
            .update_in(cx, |workspace, window, cx| {
                let thread_pane = workspace.active_pane().clone();
                workspace.split_pane(thread_pane, workspace::SplitDirection::Right, window, cx)
            })
            .unwrap();

        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });
        active_thread(&conversation_view, cx).update_in(cx, |view, window, cx| {
            view.send(window, cx);
        });
        cx.run_until_parked();
        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());

        let stream_text = |text: &str, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                connection.send_update(
                    session_id.clone(),
                    acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                        text.into(),
                    )),
                    cx,
                );
            });
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
        };

        stream_text("См. [док](https://exa", cx);
        let markdown = thread.read_with(cx, |thread, _| {
            let AgentThreadEntry::AssistantMessage(message) = &thread.entries()[1] else {
                panic!("expected an assistant message");
            };
            let AssistantMessageChunk::Message { block, .. } = &message.chunks[0] else {
                panic!("expected a message chunk");
            };
            block
                .blocks()
                .next()
                .and_then(|block| block.markdown().cloned())
                .expect("message markdown")
        });

        // Clicking to the right of the text places the selection at the end of what has streamed.
        let bounds = cx
            .debug_bounds("message-content-1-0-0")
            .expect("streamed message");
        cx.simulate_click(
            point(bounds.right() - px(2.), bounds.center().y),
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(cx.update(|window, cx| markdown.read(cx).focus_handle(cx).is_focused(window)));

        stream_text("mple.com) далее и ещё", cx);
        assert_eq!(
            markdown.read_with(cx, |markdown, _| markdown.source().to_string()),
            "См. [док](https://example.com) далее и ещё"
        );

        // Activating an item in another pane makes `Workspace` refresh the IME position.
        workspace
            .update_in(cx, |workspace, window, cx| {
                let item = cx.new(workspace::item::test::TestItem::new);
                workspace.add_item(editor_pane, Box::new(item), None, false, false, window, cx);
            })
            .unwrap();
        cx.update(|window, cx| {
            assert!(window.simulate_next_frame(cx) > 0);
        });
    }

    #[gpui::test]
    async fn test_plan_completion_does_not_add_transcript_entries(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });
        active_thread(&conversation_view, cx).update_in(cx, |view, window, cx| {
            view.send(window, cx);
        });
        cx.run_until_parked();

        let (session_id, entry_count) =
            active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
                assert_thread_list_item_count_matches_entries(view, cx);
                let thread = view.thread.read(cx);
                (thread.session_id().clone(), thread.entries().len())
            });

        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::Plan(acp_v1::Plan::new(vec![acp_v1::PlanEntry::new(
                    "Do the thing",
                    acp_v1::PlanEntryPriority::Medium,
                    acp_v1::PlanEntryStatus::InProgress,
                )])),
                cx,
            );
        });
        cx.run_until_parked();
        let plan_content = active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            view.thread
                .read(cx)
                .plan()
                .expect("active plan")
                .entries()
                .first()
                .expect("active plan entry")
                .content
                .clone()
        });

        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::Plan(acp_v1::Plan::new(vec![acp_v1::PlanEntry::new(
                    "Do the thing",
                    acp_v1::PlanEntryPriority::Medium,
                    acp_v1::PlanEntryStatus::Completed,
                )])),
                cx,
            );
        });
        cx.run_until_parked();
        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert_thread_list_item_count_matches_entries(view, cx);
        });

        connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn);
        cx.run_until_parked();
        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert_thread_list_item_count_matches_entries(view, cx);
            let thread = view.thread.read(cx);
            assert_eq!(thread.status(), ThreadStatus::Idle);
            assert_eq!(thread.entries().len(), entry_count);
            assert_eq!(thread.plan().expect("completed plan").stats().completed, 1);
            assert_eq!(thread.plan().expect("completed plan").stats().pending, 0);
            assert_eq!(
                thread
                    .plan()
                    .expect("completed plan")
                    .entries()
                    .first()
                    .expect("completed plan entry")
                    .content,
                plan_content
            );
        });

        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::Plan(acp_v1::Plan::new(vec![acp_v1::PlanEntry::new(
                    "Revise the thing",
                    acp_v1::PlanEntryPriority::High,
                    acp_v1::PlanEntryStatus::InProgress,
                )])),
                cx,
            );
        });
        cx.run_until_parked();
        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert_thread_list_item_count_matches_entries(view, cx);
            let thread = view.thread.read(cx);
            let entry = thread
                .plan()
                .expect("reopened plan")
                .entries()
                .first()
                .expect("reopened plan entry");
            assert_eq!(entry.content, plan_content);
            assert_eq!(entry.content.read(cx).source(), "Revise the thing");
            assert_eq!(thread.plan().expect("reopened plan").stats().pending, 1);
            assert_eq!(thread.entries().len(), entry_count);
        });

        active_thread(&conversation_view, cx).update(cx, |view, cx| {
            view.thread.update(cx, |thread, cx| {
                thread.clear_plan(cx);
                assert!(thread.plan().is_none());
                assert_eq!(thread.entries().len(), entry_count);
            });
        });
        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::Plan(acp_v1::Plan::new(vec![acp_v1::PlanEntry::new(
                    "Another task",
                    acp_v1::PlanEntryPriority::Medium,
                    acp_v1::PlanEntryStatus::Completed,
                )])),
                cx,
            );
        });
        cx.run_until_parked();
        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert_eq!(
                view.thread
                    .read(cx)
                    .plan()
                    .expect("next plan")
                    .stats()
                    .completed,
                1
            );
        });

        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_text("Continue", window, cx);
        });
        active_thread(&conversation_view, cx).update_in(cx, |view, window, cx| {
            view.send(window, cx);
        });
        cx.run_until_parked();
        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            assert_thread_list_item_count_matches_entries(view, cx);
            assert!(
                view.thread
                    .read(cx)
                    .plan()
                    .is_none_or(|plan| plan.is_empty(cx))
            );
        });
        connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_plan_panel_dismissal_and_status_updates(cx: &mut TestAppContext) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let entry = |status| {
            acp_v2::PlanEntry::new("Unchanged task", acp_v2::PlanEntryPriority::Medium, status)
        };
        thread.update(cx, |thread, cx| {
            thread.upsert_plan_items(
                acp_v2::PlanItems::new(
                    "status-plan",
                    vec![entry(acp_v2::PlanEntryStatus::Pending)],
                ),
                None,
                cx,
            );
        });
        cx.run_until_parked();
        let markdown = thread.read_with(cx, |thread, _| {
            thread.plan().expect("visible plan").entries()[0]
                .content
                .clone()
        });
        assert!(cx.debug_bounds("plan-status-1 Tasks").is_some());
        let plan_bounds = cx.debug_bounds("plan_summary").expect("visible plan panel");
        let dismiss = cx.debug_bounds("ICON-Close").expect("Clear Plan button");
        assert!(plan_bounds.contains(&dismiss.center()));
        cx.simulate_click(dismiss.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan_summary").is_none());
        thread.read_with(cx, |thread, _| {
            assert!(thread.plan().is_none());
            assert!(thread.plan_by_id(&"status-plan".into()).is_some());
        });
        thread.update(cx, |thread, cx| {
            for meta in [None, Some(acp_v2::Meta::new())] {
                thread.upsert_plan_items(
                    acp_v2::PlanItems::new(
                        "status-plan",
                        vec![entry(acp_v2::PlanEntryStatus::Pending).meta(meta.clone())],
                    )
                    .meta(meta.clone()),
                    meta,
                    cx,
                );
            }
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan_summary").is_none());
        thread.update(cx, |thread, cx| {
            thread.upsert_plan_items(
                acp_v2::PlanItems::new(
                    "status-plan",
                    vec![entry(acp_v2::PlanEntryStatus::InProgress)],
                ),
                None,
                cx,
            );
        });
        cx.run_until_parked();
        let summary = cx.debug_bounds("plan_summary").expect("plan disclosure");
        cx.simulate_click(summary.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan-entry-0-TodoProgress").is_some());

        for (status, summary, row) in [
            (
                acp_v2::PlanEntryStatus::Completed,
                "plan-status-All Done",
                "plan-entry-0-TodoComplete",
            ),
            (
                acp_v2::PlanEntryStatus::Cancelled,
                "plan-status-Cancelled",
                "plan-entry-0-Close",
            ),
            (
                acp_v2::PlanEntryStatus::Other("_blocked".into()),
                "plan-status-1 Tasks",
                "plan-entry-0-TodoPending",
            ),
        ] {
            thread.update(cx, |thread, cx| {
                thread.upsert_plan_items(
                    acp_v2::PlanItems::new("status-plan", vec![entry(status)]),
                    None,
                    cx,
                );
            });
            cx.run_until_parked();
            assert!(cx.debug_bounds(summary).is_some(), "{summary}");
            assert!(cx.debug_bounds(row).is_some(), "{row}");
            thread.read_with(cx, |thread, cx| {
                assert_eq!(
                    thread.plan().expect("visible plan").entries()[0].content,
                    markdown
                );
                assert_eq!(markdown.read(cx).source(), "Unchanged task");
            });
        }
        thread.update(cx, |thread, cx| {
            thread.upsert_plan_items(
                acp_v2::PlanItems::new(
                    "status-plan",
                    vec![
                        entry(acp_v2::PlanEntryStatus::Cancelled),
                        acp_v2::PlanEntry::new(
                            "Finished task",
                            acp_v2::PlanEntryPriority::Medium,
                            acp_v2::PlanEntryStatus::Completed,
                        ),
                    ],
                ),
                None,
                cx,
            );
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan-status-Finished").is_some());
        assert!(cx.debug_bounds("plan-entry-0-Close").is_some());
        assert!(cx.debug_bounds("plan-entry-1-TodoComplete").is_some());
        assert!(cx.debug_bounds("plan-status-All Done").is_none());
        thread.update(cx, |thread, cx| {
            thread.upsert_plan_items(acp_v2::PlanItems::new("status-plan", vec![]), None, cx);
            assert!(thread.plan().is_none());
            assert!(
                thread
                    .plan_by_id(&"status-plan".into())
                    .expect("emptied plan")
                    .entries()
                    .is_empty()
            );
            assert!(thread.entries().is_empty());
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("plan_summary").is_none());
        thread_view.update_in(cx, |view, window, cx| {
            assert!(view.render_activity_bar(window, cx).is_none());
        });
    }

    async fn setup_conversation_view_with_initial_content(
        agent: impl AgentServer + 'static,
        initial_content: AgentInitialContent,
        cx: &mut TestAppContext,
    ) -> (Entity<ConversationView>, &mut VisualTestContext) {
        setup_conversation_view_with_initial_content_opt(agent, Some(initial_content), cx).await
    }

    async fn setup_conversation_view_with_initial_content_opt(
        agent: impl AgentServer + 'static,
        initial_content: Option<AgentInitialContent>,
        cx: &mut TestAppContext,
    ) -> (Entity<ConversationView>, &mut VisualTestContext) {
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let agent_key = Agent::Custom { id: "Test".into() };

        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(agent),
                    connection_store.clone(),
                    agent_key.clone(),
                    None,
                    None,
                    None,
                    None,
                    initial_content,
                    workspace.downgrade(),
                    project,
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        (conversation_view, cx)
    }

    fn add_to_workspace(conversation_view: Entity<ConversationView>, cx: &mut VisualTestContext) {
        add_to_workspace_with_size(conversation_view, false, cx);
    }

    fn add_to_workspace_with_size(
        conversation_view: Entity<ConversationView>,
        fill_space: bool,
        cx: &mut VisualTestContext,
    ) {
        let workspace =
            conversation_view.read_with(cx, |thread_view, _cx| thread_view.workspace.clone());

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.add_item_to_active_pane(
                    Box::new(cx.new(|_| ThreadViewItem {
                        conversation_view: conversation_view.clone(),
                        fill_space,
                    })),
                    None,
                    true,
                    window,
                    cx,
                );
            })
            .unwrap();
    }

    struct ThreadViewItem {
        conversation_view: Entity<ConversationView>,
        fill_space: bool,
    }

    impl Item for ThreadViewItem {
        type Event = ();

        fn include_in_nav_history() -> bool {
            false
        }

        fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
            "Test".into()
        }
    }

    impl EventEmitter<()> for ThreadViewItem {}

    impl Focusable for ThreadViewItem {
        fn focus_handle(&self, cx: &App) -> FocusHandle {
            self.conversation_view.read(cx).focus_handle(cx)
        }
    }

    impl Render for ThreadViewItem {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            // Render the title editor in the element tree too. In the real app
            // it is part of the agent panel
            let title_editor = self
                .conversation_view
                .read(cx)
                .active_thread()
                .map(|t| t.read(cx).title_editor.clone());

            v_flex()
                .when(self.fill_space, |this| this.size_full())
                .children(title_editor)
                .child(self.conversation_view.clone())
        }
    }

    pub(crate) struct StubAgentServer<C> {
        connection: C,
    }

    impl<C> StubAgentServer<C> {
        pub(crate) fn new(connection: C) -> Self {
            Self { connection }
        }
    }

    impl StubAgentServer<StubAgentConnection> {
        pub(crate) fn default_response() -> Self {
            let conn = StubAgentConnection::new();
            conn.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
                acp_v1::ContentChunk::new("Default response".into()),
            )]);
            Self::new(conn)
        }
    }

    impl<C> AgentServer for StubAgentServer<C>
    where
        C: 'static + AgentConnection + Send + Clone,
    {
        fn logo(&self) -> ui::IconName {
            ui::IconName::ZedAgent
        }

        fn agent_id(&self) -> AgentId {
            "Test".into()
        }

        fn connect(
            &self,
            _delegate: AgentServerDelegate,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<gpui::Result<Rc<dyn AgentConnection>>> {
            Task::ready(Ok(Rc::new(self.connection.clone())))
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    struct FailingAgentServer;

    impl AgentServer for FailingAgentServer {
        fn logo(&self) -> ui::IconName {
            ui::IconName::AiOpenAi
        }

        fn agent_id(&self) -> AgentId {
            AgentId::new("Codex CLI")
        }

        fn connect(
            &self,
            _delegate: AgentServerDelegate,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<gpui::Result<Rc<dyn AgentConnection>>> {
            Task::ready(Err(anyhow!(
                "extracting downloaded asset for \
                 https://github.com/zed-industries/codex-acp/releases/download/v0.9.4/\
                 codex-acp-0.9.4-aarch64-pc-windows-msvc.zip: \
                 failed to iterate over archive: Invalid gzip header"
            )))
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    /// Agent server whose `connect()` fails while `fail` is `true` and
    /// returns the wrapped connection otherwise. Used to simulate the
    /// race where an external agent isn't yet registered at startup.
    pub(crate) struct FlakyAgentServer {
        connection: StubAgentConnection,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FlakyAgentServer {
        pub(crate) fn new(
            connection: StubAgentConnection,
        ) -> (Self, Arc<std::sync::atomic::AtomicBool>) {
            let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
            (
                Self {
                    connection,
                    fail: fail.clone(),
                },
                fail,
            )
        }
    }

    impl AgentServer for FlakyAgentServer {
        fn logo(&self) -> ui::IconName {
            ui::IconName::ZedAgent
        }

        fn agent_id(&self) -> AgentId {
            "Flaky".into()
        }

        fn connect(
            &self,
            _delegate: AgentServerDelegate,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<gpui::Result<Rc<dyn AgentConnection>>> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                Task::ready(Err(anyhow!(
                    "Custom agent server `Flaky` is not registered"
                )))
            } else {
                Task::ready(Ok(Rc::new(self.connection.clone())))
            }
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    fn build_test_thread(
        connection: Rc<dyn AgentConnection>,
        project: Entity<Project>,
        name: &'static str,
        session_id: acp_v2::SessionId,
        cx: &mut App,
    ) -> Entity<AcpThread> {
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        cx.new(|cx| {
            AcpThread::new(
                None,
                Some(name.into()),
                None,
                connection,
                project,
                action_log,
                session_id,
                watch::Receiver::constant(
                    acp_v2::PromptCapabilities::new()
                        .image(acp_v2::PromptImageCapabilities::new())
                        .audio(acp_v2::PromptAudioCapabilities::new())
                        .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                ),
                cx,
            )
        })
    }

    #[derive(Clone, Default)]
    struct PreloadedElicitationConnection {
        elicitation_id: Arc<Mutex<Option<ElicitationEntryId>>>,
    }

    impl AgentConnection for PreloadedElicitationConnection {
        fn agent_id(&self) -> AgentId {
            AgentId::new("preloaded-elicitation")
        }

        fn telemetry_id(&self) -> SharedString {
            "preloaded-elicitation".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            _work_dirs: PathList,
            cx: &mut App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            let session_id = acp_v2::SessionId::new("new-session");
            let thread = build_test_thread(
                self.clone(),
                project,
                "PreloadedElicitationConnection",
                session_id.clone(),
                cx,
            );
            thread.update(cx, |thread, cx| {
                thread
                    .request_elicitation(
                        acp_v2::CreateElicitationRequest::new(
                            acp_v2::ElicitationFormMode::new(
                                acp_v2::ElicitationSessionScope::new(session_id),
                                acp_v2::ElicitationSchema::new().string("name", true),
                            ),
                            "Provide a name",
                        ),
                        cx,
                    )
                    .expect("preloaded elicitation should be accepted")
                    .detach();
            });
            let elicitation_id = thread.read_with(cx, |thread, _cx| {
                thread.entries().iter().find_map(|entry| {
                    if let AgentThreadEntry::Elicitation(elicitation_id) = entry {
                        Some(elicitation_id.clone())
                    } else {
                        None
                    }
                })
            });
            *self.elicitation_id.lock() = elicitation_id;
            Task::ready(Ok(thread))
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<gpui::Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            _params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<gpui::Result<acp_v1::PromptResponse>> {
            Task::ready(Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    struct SessionCreationRequestElicitationServer {
        store: Entity<ElicitationStore>,
        response: Arc<Mutex<Option<acp_v2::ElicitationAction>>>,
    }

    impl AgentServer for SessionCreationRequestElicitationServer {
        fn logo(&self) -> ui::IconName {
            ui::IconName::ZedAgent
        }

        fn agent_id(&self) -> AgentId {
            "SessionCreationRequestElicitation".into()
        }

        fn connect(
            &self,
            _delegate: AgentServerDelegate,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<gpui::Result<Rc<dyn AgentConnection>>> {
            let connection = SessionCreationRequestElicitationConnection {
                store: self.store.clone(),
                response: self.response.clone(),
            };
            Task::ready(Ok(Rc::new(connection)))
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    struct SessionCreationRequestElicitationConnection {
        store: Entity<ElicitationStore>,
        response: Arc<Mutex<Option<acp_v2::ElicitationAction>>>,
    }

    impl AgentConnection for SessionCreationRequestElicitationConnection {
        fn agent_id(&self) -> AgentId {
            AgentId::new("session-creation-request-elicitation")
        }

        fn telemetry_id(&self) -> SharedString {
            "session-creation-request-elicitation".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            _work_dirs: PathList,
            cx: &mut App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            let thread = build_test_thread(
                self.clone(),
                project,
                "SessionCreationRequestElicitationConnection",
                acp_v2::SessionId::new("session-creation-request-elicitation-session"),
                cx,
            );
            let first_response_task = self.store.update(cx, |store, cx| {
                store
                    .request_elicitation(
                        acp_v2::CreateElicitationRequest::new(
                            acp_v2::ElicitationFormMode::new(
                                acp_v2::ElicitationRequestScope::new(acp_v2::RequestId::Number(1)),
                                acp_v2::ElicitationSchema::new().string("name", true),
                            ),
                            "Provide a name",
                        ),
                        cx,
                    )
                    .expect("first request-scoped elicitation should be accepted")
            });
            self.store
                .update(cx, |store, cx| {
                    store
                        .request_elicitation(
                            acp_v2::CreateElicitationRequest::new(
                                acp_v2::ElicitationFormMode::new(
                                    acp_v2::ElicitationRequestScope::new(
                                        acp_v2::RequestId::Number(2),
                                    ),
                                    acp_v2::ElicitationSchema::new().string("account", true),
                                ),
                                "Provide an account",
                            ),
                            cx,
                        )
                        .expect("second request-scoped elicitation should be accepted")
                })
                .detach();

            let response = self.response.clone();
            cx.spawn(async move |_cx| {
                let elicitation_response = first_response_task.await;
                *response.lock() = Some(elicitation_response.action);
                Ok(thread)
            })
        }

        fn request_elicitations(&self) -> Option<Entity<ElicitationStore>> {
            Some(self.store.clone())
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<gpui::Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            _params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<gpui::Result<acp_v1::PromptResponse>> {
            Task::ready(Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    struct ReleaseRequestElicitationServer {
        response: Arc<Mutex<Option<acp_v2::ElicitationAction>>>,
    }

    impl AgentServer for ReleaseRequestElicitationServer {
        fn logo(&self) -> ui::IconName {
            ui::IconName::ZedAgent
        }

        fn agent_id(&self) -> AgentId {
            "ReleaseRequestElicitation".into()
        }

        fn connect(
            &self,
            _delegate: AgentServerDelegate,
            _project: Entity<Project>,
            cx: &mut App,
        ) -> Task<gpui::Result<Rc<dyn AgentConnection>>> {
            let connection = ReleaseRequestElicitationConnection {
                store: cx.new(|_| ElicitationStore::default()),
                response: self.response.clone(),
            };
            Task::ready(Ok(Rc::new(connection)))
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    struct ReleaseRequestElicitationConnection {
        store: Entity<ElicitationStore>,
        response: Arc<Mutex<Option<acp_v2::ElicitationAction>>>,
    }

    impl AgentConnection for ReleaseRequestElicitationConnection {
        fn agent_id(&self) -> AgentId {
            AgentId::new("release-request-elicitation")
        }

        fn telemetry_id(&self) -> SharedString {
            "release-request-elicitation".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            _work_dirs: PathList,
            cx: &mut App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            let thread = build_test_thread(
                self.clone(),
                project,
                "ReleaseRequestElicitationConnection",
                acp_v2::SessionId::new("release-request-elicitation-session"),
                cx,
            );
            let response_task = self.store.update(cx, |store, cx| {
                store
                    .request_elicitation(
                        acp_v2::CreateElicitationRequest::new(
                            acp_v2::ElicitationFormMode::new(
                                acp_v2::ElicitationRequestScope::new(acp_v2::RequestId::Number(1)),
                                acp_v2::ElicitationSchema::new().string("name", true),
                            ),
                            "Provide a name",
                        ),
                        cx,
                    )
                    .expect("request-scoped elicitation should be accepted")
            });
            let response = self.response.clone();
            cx.spawn(async move |_cx| {
                let elicitation_response = response_task.await;
                *response.lock() = Some(elicitation_response.action);
            })
            .detach();
            Task::ready(Ok(thread))
        }

        fn request_elicitations(&self) -> Option<Entity<ElicitationStore>> {
            Some(self.store.clone())
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<gpui::Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            _params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<gpui::Result<acp_v1::PromptResponse>> {
            Task::ready(Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[derive(Clone)]
    struct ResumeOnlyAgentConnection;

    impl AgentConnection for ResumeOnlyAgentConnection {
        fn agent_id(&self) -> AgentId {
            AgentId::new("resume-only")
        }

        fn telemetry_id(&self) -> SharedString {
            "resume-only".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            _work_dirs: PathList,
            cx: &mut gpui::App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            let thread = build_test_thread(
                self,
                project,
                "ResumeOnlyAgentConnection",
                acp_v2::SessionId::new("new-session"),
                cx,
            );
            Task::ready(Ok(thread))
        }

        fn supports_resume_session(&self) -> bool {
            true
        }

        fn resume_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            _work_dirs: PathList,
            _title: Option<SharedString>,
            cx: &mut App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            let thread =
                build_test_thread(self, project, "ResumeOnlyAgentConnection", session_id, cx);
            Task::ready(Ok(thread))
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<gpui::Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            _params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<gpui::Result<acp_v1::PromptResponse>> {
            Task::ready(Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[derive(Clone, Copy)]
    enum AuthErrorSource {
        Marker,
        Sdk,
        V2,
    }

    /// Simulates an agent that requires authentication before a session can be
    /// created. `new_session` returns `AuthRequired` until `authenticate` is
    /// called with the correct method, after which sessions are created normally.
    #[derive(Clone)]
    struct AuthGatedAgentConnection {
        authenticated: Arc<Mutex<bool>>,
        auth_status: Option<watch::Receiver<Option<acp_v2::AuthStatusResponse>>>,
        new_session_calls: Arc<Mutex<usize>>,
        error_source: AuthErrorSource,
        auth_methods: Vec<acp_v2::AuthMethod>,
        authenticate_calls: Arc<Mutex<Vec<acp_v2::AuthMethodId>>>,
        terminal_auth_calls: Arc<Mutex<Vec<acp_v2::AuthMethodId>>>,
    }

    impl AuthGatedAgentConnection {
        const AUTH_METHOD_ID: &str = "login:provider/β?scope=team";
        const TERMINAL_AUTH_METHOD_ID: &str = "terminal:login/opaque";
        const OTHER_AUTH_METHOD_ID: &str = "future:login/opaque";

        fn new() -> Self {
            Self {
                authenticated: Arc::new(Mutex::new(false)),
                auth_status: None,
                new_session_calls: Default::default(),
                error_source: AuthErrorSource::Marker,
                auth_methods: vec![
                    acp_v2::AuthMethod::Other(acp_v2::OtherAuthMethod::new(
                        "_future_login",
                        Self::OTHER_AUTH_METHOD_ID,
                        "Future Login",
                        agent_client_protocol::schema::IndexMap::from([
                            ("args".into(), json!(["must-not-run"])),
                            ("details".into(), json!({"nested": [1, {"preserve": true}]})),
                            ("description".into(), json!("Not supported by this client")),
                            (
                                "_meta".into(),
                                json!({
                                    "terminal-auth": {
                                        "command": "must-not-run",
                                        "args": ["login"],
                                    },
                                }),
                            ),
                        ]),
                    )),
                    acp_v2::AuthMethod::Agent(
                        acp_v2::AuthMethodAgent::new(Self::AUTH_METHOD_ID, "Test Login")
                            .description("Sign in with the test provider")
                            .meta(serde_json::Map::from_iter([(
                                "fixture".into(),
                                json!({"nested": ["retain", 7]}),
                            )])),
                    ),
                    acp_v2::AuthMethod::Terminal(
                        acp_v2::AuthMethodTerminal::new(
                            Self::TERMINAL_AUTH_METHOD_ID,
                            "Terminal Login",
                        )
                        .description("Sign in with the terminal"),
                    ),
                ],
                authenticate_calls: Arc::new(Mutex::new(Vec::new())),
                terminal_auth_calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl AgentConnection for AuthGatedAgentConnection {
        fn agent_id(&self) -> AgentId {
            AgentId::new("auth-gated")
        }

        fn agent_display_name(&self) -> Option<&str> {
            matches!(self.error_source, AuthErrorSource::V2).then_some("Test Login Agent")
        }

        fn protocol_version(&self) -> Option<ProtocolVersion> {
            match self.error_source {
                AuthErrorSource::Marker => None,
                AuthErrorSource::Sdk => Some(ProtocolVersion::V1),
                AuthErrorSource::V2 => Some(ProtocolVersion::V2),
            }
        }

        fn telemetry_id(&self) -> SharedString {
            "auth-gated".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut gpui::App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            *self.new_session_calls.lock() += 1;
            if !*self.authenticated.lock() {
                let error = match self.error_source {
                    AuthErrorSource::Marker => anyhow!(
                        AuthRequired::new().with_description("Sign in to continue".to_string())
                    ),
                    AuthErrorSource::Sdk => anyhow!(
                        agent_client_protocol::Error::new(-32000, "Sign in to continue")
                            .data(json!({"private": "auth details"}))
                    )
                    .context("Creating session"),
                    AuthErrorSource::V2 => anyhow!(
                        acp_v2::Error::new(-32000, "Sign in to continue")
                            .data(json!({"private": "auth details"}))
                    )
                    .context("Creating session"),
                };
                return Task::ready(Err(error));
            }

            let session_id = acp_v2::SessionId::new("auth-gated-session");
            let action_log = cx.new(|_| ActionLog::new(project.clone()));
            Task::ready(Ok(cx.new(|cx| {
                AcpThread::new(
                    None,
                    None,
                    Some(work_dirs),
                    self,
                    project,
                    action_log,
                    session_id,
                    watch::Receiver::constant(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new())
                            .audio(acp_v2::PromptAudioCapabilities::new())
                            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                    ),
                    cx,
                )
            })))
        }

        fn auth_status(&self) -> Option<watch::Receiver<Option<acp_v2::AuthStatusResponse>>> {
            self.auth_status.clone()
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &self.auth_methods
        }

        fn terminal_auth_task(
            &self,
            method_id: &acp_v2::AuthMethodId,
            _cx: &App,
        ) -> Option<Task<Result<task::SpawnInTerminal>>> {
            self.terminal_auth_calls.lock().push(method_id.clone());
            None
        }

        fn authenticate(
            &self,
            method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<gpui::Result<()>> {
            self.authenticate_calls.lock().push(method_id.clone());
            if method_id == acp_v2::AuthMethodId::new(Self::AUTH_METHOD_ID) {
                *self.authenticated.lock() = true;
                Task::ready(Ok(()))
            } else {
                Task::ready(Err(anyhow::anyhow!("Unknown auth method")))
            }
        }

        fn supports_logout(&self) -> bool {
            true
        }

        fn logout(&self, _cx: &mut App) -> Task<gpui::Result<()>> {
            *self.authenticated.lock() = false;
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            _params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<gpui::Result<acp_v1::PromptResponse>> {
            unimplemented!()
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            unimplemented!()
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    /// Simulates a model which always returns a refusal response
    #[derive(Clone)]
    struct RefusalAgentConnection;

    impl AgentConnection for RefusalAgentConnection {
        fn agent_id(&self) -> AgentId {
            AgentId::new("refusal")
        }

        fn telemetry_id(&self) -> SharedString {
            "refusal".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut gpui::App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            Task::ready(Ok(cx.new(|cx| {
                let action_log = cx.new(|_| ActionLog::new(project.clone()));
                AcpThread::new(
                    None,
                    None,
                    Some(work_dirs),
                    self,
                    project,
                    action_log,
                    acp_v2::SessionId::new("test"),
                    watch::Receiver::constant(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new())
                            .audio(acp_v2::PromptAudioCapabilities::new())
                            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                    ),
                    cx,
                )
            })))
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<gpui::Result<()>> {
            unimplemented!()
        }

        fn prompt(
            &self,
            _params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<gpui::Result<acp_v1::PromptResponse>> {
            Task::ready(Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::Refusal)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            unimplemented!()
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    #[derive(Clone)]
    struct CwdCapturingConnection {
        captured_work_dirs: Arc<Mutex<Option<PathList>>>,
    }

    impl CwdCapturingConnection {
        fn new() -> Self {
            Self {
                captured_work_dirs: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl AgentConnection for CwdCapturingConnection {
        fn agent_id(&self) -> AgentId {
            AgentId::new("cwd-capturing")
        }

        fn telemetry_id(&self) -> SharedString {
            "cwd-capturing".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut gpui::App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            *self.captured_work_dirs.lock() = Some(work_dirs.clone());
            let action_log = cx.new(|_| ActionLog::new(project.clone()));
            let thread = cx.new(|cx| {
                AcpThread::new(
                    None,
                    None,
                    Some(work_dirs),
                    self.clone(),
                    project,
                    action_log,
                    acp_v2::SessionId::new("new-session"),
                    watch::Receiver::constant(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new())
                            .audio(acp_v2::PromptAudioCapabilities::new())
                            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                    ),
                    cx,
                )
            });
            Task::ready(Ok(thread))
        }

        fn supports_load_session(&self) -> bool {
            true
        }

        fn load_session(
            self: Rc<Self>,
            session_id: acp_v2::SessionId,
            project: Entity<Project>,
            work_dirs: PathList,
            _title: Option<SharedString>,
            cx: &mut App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            *self.captured_work_dirs.lock() = Some(work_dirs.clone());
            let action_log = cx.new(|_| ActionLog::new(project.clone()));
            let thread = cx.new(|cx| {
                AcpThread::new(
                    None,
                    None,
                    Some(work_dirs),
                    self.clone(),
                    project,
                    action_log,
                    session_id,
                    watch::Receiver::constant(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new())
                            .audio(acp_v2::PromptAudioCapabilities::new())
                            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                    ),
                    cx,
                )
            });
            Task::ready(Ok(thread))
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<gpui::Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            _params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<gpui::Result<acp_v1::PromptResponse>> {
            Task::ready(Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }

    pub(crate) fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            // Use an isolated DB so parallel tests can't overwrite each
            // other's global keys (e.g. the last-created entry kind).
            cx.set_global(db::AppDatabase::test_new());
            ThreadMetadataStore::init_global(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            agent_panel::init(cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            cx.set_app_identity("dev.zed.Zed", "Zed");
        });
    }

    fn active_thread(
        conversation_view: &Entity<ConversationView>,
        cx: &TestAppContext,
    ) -> Entity<ThreadView> {
        cx.read(|cx| {
            conversation_view
                .read(cx)
                .active_thread()
                .expect("No active thread")
                .clone()
        })
    }

    fn assert_thread_list_item_count_matches_entries(view: &ThreadView, cx: &App) {
        assert_eq!(
            view.list_state.item_count(),
            view.thread.read(cx).entries().len() + usize::from(view.generating_indicator_in_list)
        );
    }

    fn message_editor(
        conversation_view: &Entity<ConversationView>,
        cx: &TestAppContext,
    ) -> Entity<MessageEditor> {
        let thread = active_thread(conversation_view, cx);
        cx.read(|cx| thread.read(cx).message_editor.clone())
    }

    fn release_dropped_entities(cx: &mut VisualTestContext) {
        cx.update(|_, _| ());
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_rewind_views(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                "test1.txt": "old content 1",
                "test2.txt": "old content 2"
            }),
        )
        .await;
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let connection = Rc::new(StubAgentConnection::new());
        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::new(connection.as_ref().clone())),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    None,
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project.clone(),
                    Some(thread_store.clone()),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        let thread = conversation_view
            .read_with(cx, |view, cx| {
                view.active_thread().map(|r| r.read(cx).thread.clone())
            })
            .unwrap();

        // First user message
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
            acp_v1::ToolCall::new("tool1", "Edit file 1")
                .kind(acp_v1::ToolKind::Edit)
                .status(acp_v1::ToolCallStatus::Completed)
                .content(vec![acp_v1::ToolCallContent::Diff(
                    acp_v1::Diff::new("/project/test1.txt", "new content 1")
                        .old_text("old content 1"),
                )]),
        )]);

        thread
            .update(cx, |thread, cx| thread.send_raw("Give me a diff", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.entries().len(), 2);
        });

        conversation_view.read_with(cx, |view, cx| {
            let entry_view_state = view
                .active_thread()
                .map(|active| active.read(cx).entry_view_state.clone())
                .unwrap();
            entry_view_state.read_with(cx, |entry_view_state, _| {
                assert!(
                    entry_view_state
                        .entry(0)
                        .unwrap()
                        .message_editor()
                        .is_some()
                );
                assert!(entry_view_state.entry(1).unwrap().has_content());
            });
        });

        // Second user message
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
            acp_v1::ToolCall::new("tool2", "Edit file 2")
                .kind(acp_v1::ToolKind::Edit)
                .status(acp_v1::ToolCallStatus::Completed)
                .content(vec![acp_v1::ToolCallContent::Diff(
                    acp_v1::Diff::new("/project/test2.txt", "new content 2")
                        .old_text("old content 2"),
                )]),
        )]);

        thread
            .update(cx, |thread, cx| thread.send_raw("Another one", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let second_user_message_id = thread.read_with(cx, |thread, _| {
            assert_eq!(thread.entries().len(), 4);
            let AgentThreadEntry::UserMessage(user_message) = &thread.entries()[2] else {
                panic!();
            };
            user_message.client_id.clone().unwrap()
        });

        conversation_view.read_with(cx, |view, cx| {
            let entry_view_state = view
                .active_thread()
                .unwrap()
                .read(cx)
                .entry_view_state
                .clone();
            entry_view_state.read_with(cx, |entry_view_state, _| {
                assert!(
                    entry_view_state
                        .entry(0)
                        .unwrap()
                        .message_editor()
                        .is_some()
                );
                assert!(entry_view_state.entry(1).unwrap().has_content());
                assert!(
                    entry_view_state
                        .entry(2)
                        .unwrap()
                        .message_editor()
                        .is_some()
                );
                assert!(entry_view_state.entry(3).unwrap().has_content());
            });
        });

        // Rewind to first message
        thread
            .update(cx, |thread, cx| thread.rewind(second_user_message_id, cx))
            .await
            .unwrap();

        cx.run_until_parked();

        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.entries().len(), 2);
        });

        conversation_view.read_with(cx, |view, cx| {
            let active = view.active_thread().unwrap();
            active
                .read(cx)
                .entry_view_state
                .read_with(cx, |entry_view_state, _| {
                    assert!(
                        entry_view_state
                            .entry(0)
                            .unwrap()
                            .message_editor()
                            .is_some()
                    );
                    assert!(entry_view_state.entry(1).unwrap().has_content());

                    // Old views should be dropped
                    assert!(entry_view_state.entry(2).is_none());
                    assert!(entry_view_state.entry(3).is_none());
                });
        });
    }

    #[gpui::test]
    async fn test_regenerate_keeps_pending_subagent_edits(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                "file.txt": "original content"
            }),
        )
        .await;
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        let connection = Rc::new(StubAgentConnection::new());
        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::new(connection.as_ref().clone())),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    None,
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project.clone(),
                    Some(thread_store.clone()),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        let thread = conversation_view
            .read_with(cx, |view, cx| {
                view.active_thread().map(|r| r.read(cx).thread.clone())
            })
            .unwrap();

        // First turn: a subagent tool call. Subagent edits never appear as
        // diffs in the parent thread's entries; they are only forwarded to the
        // parent's action log through the linked-log mechanism.
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
            acp_v1::ToolCall::new("spawn1", "Subagent task")
                .name("spawn_agent")
                .kind(acp_v1::ToolKind::Other)
                .status(acp_v1::ToolCallStatus::Completed),
        )]);

        thread
            .update(cx, |thread, cx| thread.send_raw("Use a subagent", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        // Simulate the subagent editing a file: edits performed through a
        // child action log are forwarded to the parent thread's action log,
        // just like `Thread::new_subagent` wires it up.
        let parent_action_log = thread.read_with(cx, |thread, _| thread.action_log().clone());
        let subagent_action_log = cx.update(|_, cx| {
            cx.new(|_| {
                ActionLog::new(project.clone()).with_linked_action_log(parent_action_log.clone())
            })
        });

        let buffer = project
            .update(cx, |project, cx| {
                let path = project.find_project_path("file.txt", cx).unwrap();
                project.open_buffer(path, cx)
            })
            .await
            .unwrap();
        cx.update(|_, cx| {
            subagent_action_log.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| {
                buffer.set_text("edited by subagent", cx);
            });
            subagent_action_log.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
        });
        cx.run_until_parked();

        parent_action_log.read_with(cx, |log, cx| {
            assert_eq!(
                log.changed_buffers(cx).count(),
                1,
                "the subagent edit should be pending review in the parent's action log"
            );
        });

        // Second turn: a plain follow-up.
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Response".into()),
        )]);
        thread
            .update(cx, |thread, cx| thread.send_raw("Follow-up", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let follow_up_ix = thread.read_with(cx, |thread, cx| {
            thread
                .entries()
                .iter()
                .position(|entry| entry.to_markdown(cx) == "## User\n\nFollow-up\n\n")
                .unwrap()
        });

        // Edit and regenerate the follow-up message.
        let user_message_editor = conversation_view.read_with(cx, |view, cx| {
            view.active_thread()
                .unwrap()
                .read(cx)
                .entry_view_state
                .read(cx)
                .entry(follow_up_ix)
                .unwrap()
                .message_editor()
                .unwrap()
                .clone()
        });
        user_message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Edited follow-up", window, cx);
        });

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("New response".into()),
        )]);
        active_thread(&conversation_view, cx).update_in(cx, |view, window, cx| {
            view.regenerate(follow_up_ix, user_message_editor.clone(), window, cx);
        });
        cx.run_until_parked();

        // The thread should have been rewound and the edited message resent.
        thread.read_with(cx, |thread, cx| {
            let entries = thread.entries();
            assert_eq!(entries.len(), 4);
            assert_eq!(
                entries[2].to_markdown(cx),
                "## User\n\nEdited follow-up\n\n"
            );
        });

        // The subagent's edits predate the regenerated prompt, so they must be
        // auto-kept rather than rejected by the rewind.
        buffer.read_with(cx, |buffer, _| {
            assert_eq!(
                buffer.text(),
                "edited by subagent",
                "pending subagent edits should be kept when regenerating a later prompt"
            );
        });
        parent_action_log.read_with(cx, |log, cx| {
            assert_eq!(
                log.changed_buffers(cx).count(),
                0,
                "the subagent edit should have been auto-kept"
            );
        });
    }

    #[gpui::test]
    async fn test_scroll_to_most_recent_user_prompt(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();

        // Each user prompt will result in a user message entry plus an agent message entry.
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Response 1".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread = conversation_view
            .read_with(cx, |view, cx| {
                view.active_thread().map(|r| r.read(cx).thread.clone())
            })
            .unwrap();

        thread
            .update(cx, |thread, cx| thread.send_raw("Prompt 1", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Response 2".into()),
        )]);

        thread
            .update(cx, |thread, cx| thread.send_raw("Prompt 2", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        // Move somewhere else first so we're not trivially already on the last user prompt.
        active_thread(&conversation_view, cx).update(cx, |view, cx| {
            view.scroll_to_top(cx);
        });
        cx.run_until_parked();

        active_thread(&conversation_view, cx).update(cx, |view, cx| {
            view.scroll_to_user_message_index(None, cx);
            let scroll_top = view.list_state.logical_scroll_top();
            // Entries layout is: [User1, Assistant1, User2, Assistant2]
            assert_eq!(scroll_top.item_ix, 2);

            view.scroll_to_top(cx);
            view.scroll_to_user_message_index(Some(0), cx);
            let scroll_top = view.list_state.logical_scroll_top();
            assert_eq!(scroll_top.item_ix, 0);

            view.scroll_to_top(cx);
            view.scroll_to_user_message_index(Some(2), cx);
            let scroll_top = view.list_state.logical_scroll_top();
            assert_eq!(scroll_top.item_ix, 2);
        });
    }

    #[gpui::test]
    async fn test_restore_scroll_position_survives_deferred_markdown_parsing(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let repeated_destination = ListOffset {
            item_ix: 1,
            offset_in_item: px(80.0),
        };
        for (height, settle_restore, destination) in [
            (600.0, false, None),
            (1200.0, false, Some(ListOffset::default())),
            (1200.0, true, Some(ListOffset::default())),
            (1200.0, false, Some(repeated_destination)),
            (1200.0, true, Some(repeated_destination)),
        ] {
            let (thread_view, cx) = setup_pending_scroll_restore(0, cx).await;
            let list_state = thread_view.read_with(cx, |view, _| view.list_state.clone());
            let restored = ListOffset {
                item_ix: 5,
                offset_in_item: px(if settle_restore { 2048.0 } else { 40.0 }),
            };
            if settle_restore {
                list_state.scroll_to(restored);
            }
            let draw = |cx: &mut VisualTestContext| {
                cx.draw(
                    point(px(0.0), px(0.0)),
                    size(px(800.0), px(height)),
                    |_, _| thread_view.clone().into_any_element(),
                );
            };
            for frame in 0..if settle_restore { 4 } else { 1 } {
                if frame > 0 {
                    cx.run_until_parked();
                }
                draw(cx);
                assert_eq!(list_state.logical_scroll_top(), restored);
                assert!(!list_state.is_following_tail());
            }

            let mut expected = restored;
            if let Some(destination) = destination {
                expected = destination;
                thread_view.update(cx, |view, cx| view.scroll_to_top(cx));
                draw(cx);
                assert_eq!(list_state.logical_scroll_top(), ListOffset::default());
                assert!(!list_state.is_following_tail());
                assert!(thread_view.read_with(cx, |view, cx| {
                    view.thread
                        .read(cx)
                        .entries()
                        .get(1)
                        .is_some_and(|entry| entry.has_pending_markdown_render(cx))
                }));

                if destination != ListOffset::default() {
                    for target in [
                        ListOffset {
                            item_ix: 3,
                            offset_in_item: px(20.0),
                        },
                        destination,
                    ] {
                        list_state.scroll_to(target);
                        draw(cx);
                        assert_eq!(list_state.logical_scroll_top(), target);
                        assert!(!list_state.is_following_tail());
                    }
                }
            }

            for _ in 0..3 {
                draw(cx);
                cx.run_until_parked();
                assert_eq!(list_state.logical_scroll_top(), expected);
                assert!(!list_state.is_following_tail());
            }
            assert_eq!(
                list_state
                    .bounds_for_item(expected.item_ix)
                    .map(|bounds| bounds.top()),
                Some(list_state.viewport_bounds().top() - expected.offset_in_item),
            );
        }
    }

    #[gpui::test]
    async fn test_scroll_to_end_during_pending_restore_renders_bottom(cx: &mut TestAppContext) {
        init_test(cx);
        let (thread_view, cx) = setup_pending_scroll_restore(0, cx).await;
        let list_state = thread_view.read_with(cx, |view, _| view.list_state.clone());
        draw_restored_thread(&thread_view, cx);
        assert!(!list_state.is_following_tail());

        thread_view.update(cx, |view, cx| view.scroll_to_end(cx));
        assert_eq!(
            list_state.logical_scroll_top(),
            ListOffset {
                item_ix: 8,
                offset_in_item: px(0.0),
            },
        );
        for _ in 0..3 {
            draw_restored_thread(&thread_view, cx);
            assert!(list_state.is_following_tail());
            cx.run_until_parked();
        }
        assert_eq!(
            list_state.bounds_for_item(7).map(|bounds| bounds.bottom()),
            Some(list_state.viewport_bounds().bottom()),
        );
    }

    #[gpui::test]
    async fn test_scrollbar_drag_cancels_pending_restore(cx: &mut TestAppContext) {
        init_test(cx);
        for draw_during_drag in [false, true] {
            let (thread_view, cx) = setup_pending_scroll_restore(40, cx).await;
            let list_state = thread_view.read_with(cx, |view, _| view.list_state.clone());
            let restored = ListOffset {
                item_ix: 5,
                offset_in_item: px(40.0),
            };
            draw_restored_thread(&thread_view, cx);
            list_state.scrollbar_drag_started();
            if draw_during_drag {
                draw_restored_thread(&thread_view, cx);
            }
            assert_eq!(list_state.logical_scroll_top(), restored);
            assert!(!list_state.is_following_tail());
            list_state.set_offset_from_scrollbar(point(px(0.0), px(-100_000.0)));
            list_state.scrollbar_drag_ended();
            assert!(list_state.is_following_tail());
            assert_eq!(
                list_state.logical_scroll_top(),
                ListOffset {
                    item_ix: 48,
                    offset_in_item: px(0.0),
                },
            );

            for _ in 0..3 {
                draw_restored_thread(&thread_view, cx);
                assert!(list_state.is_following_tail());
                cx.run_until_parked();
            }
            assert_eq!(
                list_state.bounds_for_item(47).map(|bounds| bounds.bottom()),
                Some(list_state.viewport_bounds().bottom()),
            );
        }
    }

    #[gpui::test]
    async fn test_scroll_to_most_recent_user_prompt_falls_back_to_bottom_without_user_messages(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;

        // With no entries, scrolling should be a no-op and must not panic.
        active_thread(&conversation_view, cx).update(cx, |view, cx| {
            view.scroll_to_user_message_index(None, cx);
            let scroll_top = view.list_state.logical_scroll_top();
            assert_eq!(scroll_top.item_ix, 0);
        });
    }

    #[gpui::test]
    async fn test_scroll_to_user_message_lands_on_ask_user_elicitation_answer(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("ask-user-1");
        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
            acp_v1::ToolCall::new(
                acp_v1::ToolCallId::new(tool_call_id.0.clone()),
                "Which directory should we explore?",
            )
            .kind(acp_v1::ToolKind::Other)
            .status(acp_v1::ToolCallStatus::InProgress)
            .meta(acp_thread::meta_with_tool_name("ask_user")),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread = conversation_view
            .read_with(cx, |view, cx| {
                view.active_thread().map(|r| r.read(cx).thread.clone())
            })
            .unwrap();

        thread
            .update(cx, |thread, cx| {
                thread.send_raw("List the top directories, then ask which to explore", cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let response_task = thread.update(cx, |thread, cx| {
            thread
                .request_elicitation(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id.clone())
                                .tool_call_id(tool_call_id.clone()),
                            acp_v2::ElicitationSchema::new().string("other", true),
                        ),
                        "Which directory should we explore?",
                    ),
                    cx,
                )
                .expect("ask_user elicitation should be accepted")
        });

        let elicitation_id = thread.read_with(cx, |thread, _| {
            thread.entries().iter().find_map(|entry| {
                if let AgentThreadEntry::Elicitation(id) = entry {
                    Some(id.clone())
                } else {
                    None
                }
            })
        });
        let elicitation_id = elicitation_id.expect("elicitation entry should exist");

        let other_answer = agent_client_protocol::schema::IndexMap::from([(
            "other".to_string(),
            acp_v2::ElicitationContentValue::from("delve into src"),
        )]);
        thread.update(cx, |thread, cx| {
            thread.respond_to_elicitation(
                &elicitation_id,
                acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
                    acp_v2::ElicitationAcceptAction::new().content(other_answer),
                )),
                cx,
            );
        });
        response_task.await;
        cx.run_until_parked();

        thread.update(cx, |thread, cx| {
            thread
                .handle_session_update(
                    acp_v1::SessionUpdate::ToolCallUpdate(acp_v1::ToolCallUpdate::new(
                        acp_v1::ToolCallId::new(tool_call_id.0.clone()),
                        acp_v1::ToolCallUpdateFields::new()
                            .title("Answered: delve into src")
                            .status(acp_v1::ToolCallStatus::Completed),
                    )),
                    cx,
                )
                .expect("ask_user tool call should update");
            thread
                .handle_session_update(
                    acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                        "I'll explore src in depth.".into(),
                    )),
                    cx,
                )
                .expect("follow-up assistant message should apply");
        });
        cx.run_until_parked();

        thread.read_with(cx, |thread, _| {
            let entries = thread.entries();
            assert_eq!(entries.len(), 4);
            assert!(matches!(entries[0], AgentThreadEntry::UserMessage(_)));
            assert!(matches!(entries[1], AgentThreadEntry::ToolCall(_)));
            assert!(matches!(entries[2], AgentThreadEntry::Elicitation(_)));
            assert!(matches!(entries[3], AgentThreadEntry::AssistantMessage(_)));
        });

        active_thread(&conversation_view, cx).update(cx, |view, cx| {
            view.scroll_to_top(cx);
            view.scroll_to_user_message_index(None, cx);
            let scroll_top = view.list_state.logical_scroll_top();
            assert_eq!(
                scroll_top.item_ix, 1,
                "scroll should land on the ask_user tool call that holds the Other answer, not the original prompt"
            );
        });
    }

    #[gpui::test]
    async fn test_scroll_to_user_message_skips_accepted_url_elicitation(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("sign-in-1");
        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
            acp_v1::ToolCall::new(
                acp_v1::ToolCallId::new(tool_call_id.0.clone()),
                "Sign in to continue",
            )
            .kind(acp_v1::ToolKind::Other)
            .status(acp_v1::ToolCallStatus::InProgress),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread = conversation_view
            .read_with(cx, |view, cx| {
                view.active_thread().map(|r| r.read(cx).thread.clone())
            })
            .unwrap();

        thread
            .update(cx, |thread, cx| {
                thread.send_raw("Fetch my private repos", cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let response_task = thread.update(cx, |thread, cx| {
            thread
                .request_elicitation(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationUrlMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id.clone())
                                .tool_call_id(tool_call_id.clone()),
                            acp_v2::ElicitationId::new("sign-in-url-1"),
                            "https://example.com/sign-in",
                        ),
                        "Continue in the browser",
                    ),
                    cx,
                )
                .expect("URL elicitation should be accepted")
        });

        let elicitation_id = thread.read_with(cx, |thread, _| {
            thread.entries().iter().find_map(|entry| {
                if let AgentThreadEntry::Elicitation(id) = entry {
                    Some(id.clone())
                } else {
                    None
                }
            })
        });
        let elicitation_id = elicitation_id.expect("elicitation entry should exist");

        thread.update(cx, |thread, cx| {
            thread.respond_to_elicitation(
                &elicitation_id,
                acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
                    acp_v2::ElicitationAcceptAction::new(),
                )),
                cx,
            );
        });
        response_task.await;
        cx.run_until_parked();

        thread.update(cx, |thread, cx| {
            thread
                .handle_session_update(
                    acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                        "Waiting for sign-in to finish.".into(),
                    )),
                    cx,
                )
                .expect("follow-up assistant message should apply");
        });
        cx.run_until_parked();

        thread.read_with(cx, |thread, _| {
            let entries = thread.entries();
            assert_eq!(entries.len(), 4);
            assert!(matches!(entries[0], AgentThreadEntry::UserMessage(_)));
            assert!(matches!(entries[1], AgentThreadEntry::ToolCall(_)));
            assert!(matches!(entries[2], AgentThreadEntry::Elicitation(_)));
            assert!(matches!(entries[3], AgentThreadEntry::AssistantMessage(_)));
            let (_, elicitation) = thread
                .elicitation(&elicitation_id)
                .expect("elicitation should be stored");
            assert!(matches!(
                elicitation.status,
                acp_thread::ElicitationStatus::Accepted
            ));
        });

        active_thread(&conversation_view, cx).update(cx, |view, cx| {
            view.scroll_to_top(cx);
            view.scroll_to_user_message_index(None, cx);
            let scroll_top = view.list_state.logical_scroll_top();
            assert_eq!(
                scroll_top.item_ix, 0,
                "consenting to open a URL is not a user answer, so scroll should land on the prompt"
            );
        });
    }

    fn bind_default_linux_keymap(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-linux.json",
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(bindings);
        });
    }

    fn simulate_key_press_and_release(cx: &mut VisualTestContext, keys: &str) {
        for key in keys.split_whitespace() {
            cx.simulate_keystrokes(key);
            cx.update(|window, cx| {
                window.dispatch_event(
                    gpui::PlatformInput::KeyUp(gpui::KeyUpEvent {
                        keystroke: gpui::Keystroke::parse_with_os(key, cx.platform_info().os)
                            .expect("valid test keystroke"),
                    }),
                    cx,
                );
            });
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_elicitation_auto_focuses_when_panel_focused_and_editor_empty(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        bind_default_linux_keymap(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Let me check with you.".into()),
        )]);
        let (conversation_view, cx) =
            setup_full_size_conversation_and_send(connection, "Ask me which approach", cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let editor_focus =
            thread_view.read_with(cx, |view, cx| view.message_editor.focus_handle(cx));

        cx.update(|window, cx| window.focus(&editor_focus, cx));
        cx.run_until_parked();
        assert!(cx.update(|window, _| editor_focus.is_focused(window)));

        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let response_task = thread.update(cx, |thread, cx| {
            thread
                .request_elicitation(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id),
                            acp_v2::ElicitationSchema::new().property(
                                "choice",
                                acp_v2::StringPropertySchema::new()
                                    .enum_values(vec!["Approach A".into(), "Approach B".into()]),
                                true,
                            ),
                        ),
                        "Which approach should I take?",
                    ),
                    cx,
                )
                .expect("elicitation should be accepted")
        });
        cx.run_until_parked();

        let elicitation_id = thread
            .read_with(cx, |thread, _| {
                thread.entries().iter().find_map(|entry| {
                    if let AgentThreadEntry::Elicitation(id) = entry {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
            })
            .expect("elicitation entry should exist");

        assert!(
            cx.update(|window, cx| {
                thread_view
                    .read(cx)
                    .is_elicitation_focused(&elicitation_id, window, cx)
            }),
            "new elicitation should auto-focus when panel is focused and message editor is empty"
        );

        simulate_key_press_and_release(cx, "down enter");
        let response = response_task.await;
        cx.run_until_parked();

        assert_eq!(
            response.action,
            acp_v2::ElicitationAction::Accept(acp_v2::ElicitationAcceptAction::new().content(
                agent_client_protocol::schema::IndexMap::from([(
                    "choice".to_string(),
                    acp_v2::ElicitationContentValue::from("Approach B"),
                )]),
            ))
        );
        assert!(
            cx.update(|window, _| editor_focus.is_focused(window)),
            "focus should return to the message editor after submitting"
        );
    }

    #[gpui::test]
    async fn test_elicitation_does_not_steal_focus_when_editor_non_empty_and_shift_alt_e_focuses_it(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        bind_default_linux_keymap(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Let me check with you.".into()),
        )]);
        let (conversation_view, cx) =
            setup_full_size_conversation_and_send(connection, "Ask me", cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let editor_focus =
            thread_view.read_with(cx, |view, cx| view.message_editor.focus_handle(cx));

        cx.update(|window, cx| window.focus(&editor_focus, cx));
        cx.simulate_input("draft text");
        cx.run_until_parked();

        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let _response_task = thread.update(cx, |thread, cx| {
            thread
                .request_elicitation(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id),
                            acp_v2::ElicitationSchema::new().property(
                                "choice",
                                acp_v2::StringPropertySchema::new()
                                    .enum_values(vec!["Yes".into(), "No".into()]),
                                true,
                            ),
                        ),
                        "Proceed?",
                    ),
                    cx,
                )
                .expect("elicitation should be accepted")
        });
        cx.run_until_parked();

        let elicitation_id = thread
            .read_with(cx, |thread, _| {
                thread.entries().iter().find_map(|entry| {
                    if let AgentThreadEntry::Elicitation(id) = entry {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
            })
            .expect("elicitation entry should exist");

        assert!(
            cx.update(|window, _| editor_focus.is_focused(window)),
            "new elicitation must not steal focus when the user has text in the message editor"
        );

        simulate_key_press_and_release(cx, "shift-alt-e");
        assert!(
            cx.update(|window, cx| {
                thread_view
                    .read(cx)
                    .is_elicitation_focused(&elicitation_id, window, cx)
            }),
            "shift-alt-e should move focus into the pending elicitation"
        );

        simulate_key_press_and_release(cx, "escape");
        assert!(
            cx.update(|window, _| editor_focus.is_focused(window)),
            "escape should return focus to the message editor"
        );
        thread.read_with(cx, |thread, _| {
            let (_, elicitation) = thread
                .elicitation(&elicitation_id)
                .expect("elicitation should still exist");
            assert!(
                matches!(elicitation.status, ElicitationStatus::Pending { .. }),
                "escape must not cancel or decline the elicitation"
            );
        });
        assert!(
            !thread_view.read_with(cx, |view, cx| view.message_editor.read(cx).is_empty(cx)),
            "draft text in message editor should be preserved"
        );
    }

    #[gpui::test]
    async fn test_focus_elicitation_cycles_multiple_pending_and_advances_after_submit(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        bind_default_linux_keymap(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("I have two questions.".into()),
        )]);
        let (conversation_view, cx) =
            setup_full_size_conversation_and_send(connection, "Ask two questions", cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let editor_focus =
            thread_view.read_with(cx, |view, cx| view.message_editor.focus_handle(cx));

        cx.update(|window, cx| window.focus(&editor_focus, cx));
        cx.run_until_parked();

        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let first_response_task = thread.update(cx, |thread, cx| {
            thread
                .request_elicitation(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id.clone()),
                            acp_v2::ElicitationSchema::new().property(
                                "choice",
                                acp_v2::StringPropertySchema::new()
                                    .enum_values(vec!["First A".into(), "First B".into()]),
                                true,
                            ),
                        ),
                        "First question",
                    ),
                    cx,
                )
                .expect("first elicitation should be accepted")
        });
        cx.run_until_parked();

        let second_response_task = thread.update(cx, |thread, cx| {
            thread
                .request_elicitation(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id),
                            acp_v2::ElicitationSchema::new().property(
                                "choice",
                                acp_v2::StringPropertySchema::new()
                                    .enum_values(vec!["Second A".into(), "Second B".into()]),
                                true,
                            ),
                        ),
                        "Second question",
                    ),
                    cx,
                )
                .expect("second elicitation should be accepted")
        });
        cx.run_until_parked();

        let elicitation_ids = thread.read_with(cx, |thread, _| {
            thread
                .entries()
                .iter()
                .filter_map(|entry| {
                    if let AgentThreadEntry::Elicitation(id) = entry {
                        Some(id.clone())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(elicitation_ids.len(), 2);
        let first_id = elicitation_ids[0].clone();
        let second_id = elicitation_ids[1].clone();

        // First auto-focused; second arrival must not steal focus away from first.
        assert!(cx.update(|window, cx| {
            thread_view
                .read(cx)
                .is_elicitation_focused(&first_id, window, cx)
        }));

        // shift-alt-e cycles to second elicitation.
        simulate_key_press_and_release(cx, "shift-alt-e");
        assert!(cx.update(|window, cx| {
            thread_view
                .read(cx)
                .is_elicitation_focused(&second_id, window, cx)
        }));

        // Submit second elicitation with Enter (default "Second A"): focus should move to first.
        simulate_key_press_and_release(cx, "enter");
        let second_response = second_response_task.await;
        cx.run_until_parked();
        assert_eq!(
            second_response.action,
            acp_v2::ElicitationAction::Accept(acp_v2::ElicitationAcceptAction::new().content(
                agent_client_protocol::schema::IndexMap::from([(
                    "choice".to_string(),
                    acp_v2::ElicitationContentValue::from("Second A"),
                )]),
            ))
        );
        assert!(
            cx.update(|window, cx| {
                thread_view
                    .read(cx)
                    .is_elicitation_focused(&first_id, window, cx)
            }),
            "focus should automatically advance to the next remaining pending elicitation"
        );

        // Navigate from First A -> First B -> Submit -> Decline and press Enter to decline.
        simulate_key_press_and_release(cx, "down down right enter");
        let first_response = first_response_task.await;
        cx.run_until_parked();
        assert_eq!(first_response.action, acp_v2::ElicitationAction::Decline);
        assert!(
            cx.update(|window, _| editor_focus.is_focused(window)),
            "focus should return to message editor once no pending elicitations remain"
        );
    }

    #[gpui::test]
    async fn test_multi_question_elicitation_steps_and_validation_in_thread_view(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        bind_default_linux_keymap(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("I have a few questions.".into()),
        )]);
        let (conversation_view, cx) =
            setup_full_size_conversation_and_send(connection, "Ask questions", cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let editor_focus =
            thread_view.read_with(cx, |view, cx| view.message_editor.focus_handle(cx));
        cx.update(|window, cx| window.focus(&editor_focus, cx));
        cx.run_until_parked();

        let response_task = thread.update(cx, |thread, cx| {
            thread
                .request_elicitation(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id),
                            acp_v2::ElicitationSchema::new()
                                .property(
                                    "q1",
                                    acp_v2::StringPropertySchema::new()
                                        .enum_values(vec!["Option 1A".into(), "Option 1B".into()]),
                                    false,
                                )
                                .string("q1_other", false)
                                .string("required_note", true)
                                .property(
                                    "q2",
                                    acp_v2::StringPropertySchema::new()
                                        .enum_values(vec!["Option 2A".into(), "Option 2B".into()]),
                                    true,
                                ),
                        ),
                        "Please answer these questions.",
                    ),
                    cx,
                )
                .expect("multi-question elicitation should be accepted")
        });
        cx.run_until_parked();

        // Step 1: q1 starts on "Option 1A"; Enter advances to step 2 (required_note) without changing q1.
        simulate_key_press_and_release(cx, "enter");
        // Step 2: leave required_note empty and peek ahead to step 3 (q2).
        simulate_key_press_and_release(cx, "enter");
        // Step 3: pick "Option 2B" and press Enter to submit.
        simulate_key_press_and_release(cx, "down enter");
        cx.run_until_parked();

        // Validation fails on required_note, jumping back to step 2 and focusing required_note.
        cx.simulate_input("my note");
        // Advance back to step 3 (which still has "Option 2B" selected) and submit.
        simulate_key_press_and_release(cx, "enter enter");

        let response = response_task.await;
        cx.run_until_parked();
        assert_eq!(
            response.action,
            acp_v2::ElicitationAction::Accept(acp_v2::ElicitationAcceptAction::new().content(
                agent_client_protocol::schema::IndexMap::from([
                    (
                        "q1".to_string(),
                        acp_v2::ElicitationContentValue::from("Option 1A"),
                    ),
                    (
                        "required_note".to_string(),
                        acp_v2::ElicitationContentValue::from("my note"),
                    ),
                    (
                        "q2".to_string(),
                        acp_v2::ElicitationContentValue::from("Option 2B"),
                    ),
                ]),
            ))
        );
        assert!(
            cx.update(|window, _| editor_focus.is_focused(window)),
            "focus should return to message editor after submitting multi-question elicitation"
        );
    }

    #[gpui::test]
    async fn test_request_scoped_elicitation_keyboard_focus_and_escape(cx: &mut TestAppContext) {
        init_test(cx);
        bind_default_linux_keymap(cx);

        let store = cx.update(|cx| cx.new(|_| ElicitationStore::default()));
        let response = Arc::new(Mutex::new(None));
        let (conversation_view, cx) = setup_conversation_view(
            SessionCreationRequestElicitationServer {
                store: store.clone(),
                response: response.clone(),
            },
            cx,
        )
        .await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        cx.run_until_parked();

        let request_ids = store.read_with(cx, |store, _| {
            store
                .elicitations()
                .iter()
                .map(|elicitation| elicitation.id.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(request_ids.len(), 2);
        let first_id = request_ids[0].clone();
        let second_id = request_ids[1].clone();

        let conversation_focus =
            conversation_view.read_with(cx, |view, _| view.focus_handle.clone());
        cx.update(|window, cx| window.focus(&conversation_focus, cx));
        cx.run_until_parked();

        // Dispatch FocusElicitation to focus first request-scoped elicitation, then cycle to second.
        cx.dispatch_action(FocusElicitation);
        cx.run_until_parked();
        assert!(cx.update(|window, cx| {
            conversation_view
                .read(cx)
                .is_request_elicitation_focused(&first_id, window, cx)
        }));

        cx.dispatch_action(FocusElicitation);
        cx.run_until_parked();
        assert!(cx.update(|window, cx| {
            conversation_view
                .read(cx)
                .is_request_elicitation_focused(&second_id, window, cx)
        }));

        // Escape unfocuses request-scoped elicitation back to conversation_view without canceling.
        simulate_key_press_and_release(cx, "escape");
        assert!(cx.update(|window, _| conversation_focus.is_focused(window)));

        // Re-focus first elicitation, type name, submit with Enter.
        cx.dispatch_action(FocusElicitation);
        cx.run_until_parked();
        cx.simulate_input("Ada");
        simulate_key_press_and_release(cx, "enter");

        assert_eq!(
            *response.lock(),
            Some(acp_v2::ElicitationAction::Accept(
                acp_v2::ElicitationAcceptAction::new().content(
                    agent_client_protocol::schema::IndexMap::from([(
                        "name".to_string(),
                        acp_v2::ElicitationContentValue::from("Ada"),
                    )]),
                )
            ))
        );
    }

    #[gpui::test]
    async fn test_thread_search_finds_matches_across_entries(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new(
                "Yes, you can substitute banana for plantain in this recipe.".into(),
            ),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());

        thread
            .update(cx, |thread, cx| {
                thread.send_raw("Can I use banana here?", cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new(
                "Banana yogurt also works as a topping; whisk the banana smooth first.".into(),
            ),
        )]);

        thread
            .update(cx, |thread, cx| {
                thread.send_raw("What about as a topping?", cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("banana", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        let (match_count, active_text) =
            bar.read_with(cx, |bar, cx| (bar.match_count(), bar.active_match_text(cx)));
        assert_eq!(
            match_count, 4,
            "expected 4 matches for case-insensitive 'banana'"
        );
        assert_eq!(active_text.as_deref(), Some("1/4"));

        thread_view.read_with(cx, |view, _| {
            assert_eq!(view.list_state.logical_scroll_top().item_ix, 0);
        });

        bar.update_in(cx, |bar, window, cx| {
            bar.select_next_match(&super::thread_search_bar::SelectNextThreadMatch, window, cx);
        });
        cx.run_until_parked();
        let active_text_2 = bar.read_with(cx, |bar, cx| bar.active_match_text(cx));
        assert_eq!(active_text_2.as_deref(), Some("2/4"));

        bar.update_in(cx, |bar, window, cx| {
            bar.select_prev_match(
                &super::thread_search_bar::SelectPreviousThreadMatch,
                window,
                cx,
            );
        });
        let active_text_3 = bar.read_with(cx, |bar, cx| bar.active_match_text(cx));
        assert_eq!(active_text_3.as_deref(), Some("1/4"));

        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("apple", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        let (match_count_apple, active_text_apple) =
            bar.read_with(cx, |bar, cx| (bar.match_count(), bar.active_match_text(cx)));
        assert_eq!(match_count_apple, 0);
        assert_eq!(active_text_apple.as_deref(), Some("0/0"));
    }

    #[gpui::test]
    async fn test_thread_search_skips_link_destinations(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new(
                "Updated [docs/guava.md](file:///project/docs/guava.md) as asked.".into(),
            ),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Update the docs", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("guava", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_source_ranges()),
            vec![14..19],
            "only the link label renders, so the destination must not match",
        );

        thread.read_with(cx, |thread, cx| {
            let markdown = thread
                .entries()
                .iter()
                .find_map(|entry| match entry {
                    AgentThreadEntry::AssistantMessage(message) => {
                        message.chunks.iter().find_map(|chunk| match chunk {
                            AssistantMessageChunk::Message { block, .. } => {
                                block.markdowns().next()
                            }
                            AssistantMessageChunk::Thought { .. } => None,
                        })
                    }
                    _ => None,
                })
                .expect("assistant message should have markdown");

            assert_eq!(
                markdown.read(cx).search_highlights(),
                &[14..19],
                "should only highlight the link label"
            );
        });
    }

    #[gpui::test]
    async fn test_thread_search_includes_expanded_thinking_blocks(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![
            acp_v1::SessionUpdate::AgentThoughtChunk(acp_v1::ContentChunk::new(
                "Hidden papaya reasoning.".into(),
            )),
            acp_v1::SessionUpdate::AgentThoughtChunk(acp_v1::ContentChunk::new(
                acp_v1::ContentBlock::Resource(acp_v1::EmbeddedResource::new(
                    acp_v1::EmbeddedResourceResource::TextResourceContents(
                        acp_v1::TextResourceContents::new(
                            "A second hidden papaya.",
                            "thought://details",
                        )
                        .mime_type("text/markdown".to_string()),
                    ),
                )),
            )),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                "Final answer without that fruit.".into(),
            )),
        ]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Think this through", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let (assistant_entry_ix, thought_chunk_ix) = thread.read_with(cx, |thread, _| {
            thread
                .entries()
                .iter()
                .enumerate()
                .find_map(|(entry_ix, entry)| match entry {
                    AgentThreadEntry::AssistantMessage(message) => message
                        .chunks
                        .iter()
                        .position(|chunk| matches!(chunk, AssistantMessageChunk::Thought { .. }))
                        .map(|chunk_ix| (entry_ix, chunk_ix)),
                    _ => None,
                })
                .expect("assistant thought chunk should exist")
        });

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("papaya", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            0,
            "collapsed thinking content should not be searched",
        );

        thread_view.update(cx, |view, cx| {
            view.entry_view_state.update(cx, |state, cx| {
                state.toggle_thinking_block_expansion((assistant_entry_ix, thought_chunk_ix), cx);
            });
        });
        bar.update_in(cx, |bar, window, cx| {
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            2,
            "every Markdown leaf in expanded thinking content should be searchable",
        );
    }

    #[gpui::test]
    async fn test_keyed_updates_preserve_unchanged_thought_scroll_position(
        cx: &mut TestAppContext,
    ) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread.update(cx, |thread, cx| {
            thread
                .upsert_assistant_message(
                    acp_v2::AgentMessage::new("answer").content(vec!["answer".into()]),
                    cx,
                )
                .expect("answer");
            thread
                .upsert_thought(
                    acp_v2::AgentThought::new("thought").content(vec!["thought".into()]),
                    cx,
                )
                .expect("thought");
        });
        cx.run_until_parked();
        let handle = thread_view.read_with(cx, |view, cx| {
            view.entry_view_state
                .read(cx)
                .entry(0)
                .and_then(|entry| entry.scroll_handle_for_assistant_message_chunk(1))
                .expect("thought scroll handle")
        });
        struct ThoughtScrollView(gpui::ScrollHandle);
        impl Render for ThoughtScrollView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div()
                    .id("thought-scroll-test")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.0)
                    .child(div().h(px(300.)).w_full())
            }
        }
        let draw = |cx: &mut VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, cx| {
                cx.new(|_| ThoughtScrollView(handle.clone()))
                    .into_any_element()
            });
        };
        draw(cx);
        assert_eq!(handle.offset().y, px(-200.));
        handle.set_offset(point(px(0.), px(-40.)));
        draw(cx);
        assert_eq!(handle.offset().y, px(-40.));

        for update_other_message in [false, true] {
            thread
                .update(cx, |thread, cx| {
                    if update_other_message {
                        thread.upsert_assistant_message(
                            acp_v2::AgentMessage::new("answer").content(vec!["new answer".into()]),
                            cx,
                        )
                    } else {
                        thread.upsert_thought(
                            acp_v2::AgentThought::new("thought").meta(acp_v2::Meta::from_iter([(
                                "label".into(),
                                serde_json::json!("new"),
                            )])),
                            cx,
                        )
                    }
                })
                .expect("update without changing thought content");
            cx.run_until_parked();
            draw(cx);
            assert_eq!(handle.offset().y, px(-40.));
        }

        thread
            .update(cx, |thread, cx| {
                thread.upsert_thought(
                    acp_v2::AgentThought::new("thought").content(vec!["thought".into()]),
                    cx,
                )
            })
            .expect("identical thought snapshot");
        cx.run_until_parked();
        draw(cx);
        assert_eq!(handle.offset().y, px(-40.));

        thread
            .update(cx, |thread, cx| {
                thread.upsert_thought(
                    acp_v2::AgentThought::new("thought").content(vec!["new thought".into()]),
                    cx,
                )
            })
            .expect("changed thought content still follows the bottom");
        cx.run_until_parked();
        draw(cx);
        assert_eq!(handle.offset().y, px(-200.));
    }

    #[gpui::test]
    async fn test_keyed_thought_snapshot_keeps_expansion_on_original_chunk(
        cx: &mut TestAppContext,
    ) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| {
                thread.upsert_thought(
                    acp_v2::AgentThought::new("first-thought").content(vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new("Old papaya thought")),
                    ]),
                    cx,
                )
            })
            .expect("initial keyed thought");
        cx.run_until_parked();
        thread
            .update(cx, |thread, cx| {
                thread.upsert_assistant_message(
                    acp_v2::AgentMessage::new("answer").content(vec![acp_v2::ContentBlock::Text(
                        acp_v2::TextContent::new("Final answer"),
                    )]),
                    cx,
                )
            })
            .expect("initial keyed answer");
        cx.run_until_parked();

        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();
        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread search bar");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("mango", window, cx);
            });
            bar.update_matches(window, cx);
        });
        thread_view.update(cx, |view, cx| {
            view.entry_view_state.update(cx, |state, cx| {
                state.toggle_thinking_block_expansion((0, 0), cx);
            });
        });
        cx.run_until_parked();

        thread
            .update(cx, |thread, cx| {
                thread.upsert_thought(
                    acp_v2::AgentThought::new("first-thought").content(vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new("New mango thought")),
                    ]),
                    cx,
                )?;
                thread.upsert_thought(
                    acp_v2::AgentThought::new("second-thought").content(vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new("Another thought")),
                    ]),
                    cx,
                )
            })
            .expect("replace original thought and add another");
        cx.run_until_parked();
        cx.executor()
            .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
        cx.run_until_parked();

        thread.read_with(cx, |thread, _| {
            let Some(AgentThreadEntry::AssistantMessage(message)) = thread.entries().first() else {
                panic!("assistant entry should remain at its first position");
            };
            assert_eq!(message.chunks.len(), 3);
            assert!(matches!(
                message.chunks.first(),
                Some(AssistantMessageChunk::Thought { .. })
            ));
            assert!(matches!(
                message.chunks.get(1),
                Some(AssistantMessageChunk::Message { .. })
            ));
            assert!(matches!(
                message.chunks.get(2),
                Some(AssistantMessageChunk::Thought { .. })
            ));
        });
        thread_view.read_with(cx, |view, cx| {
            assert!(
                view.entry_view_state
                    .read(cx)
                    .thinking_block_state((0, 0), cx)
                    .0,
                "the replaced thought must retain its expansion",
            );
        });
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            1,
            "replacement content in the original expanded thought should be searchable",
        );
    }

    #[gpui::test]
    async fn test_empty_assistant_text_followed_by_image_is_rendered(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new("".into())),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(png_image())),
        ]);
        let (_conversation_view, cx) =
            setup_full_size_conversation_and_send(connection, "Show an image", cx).await;

        let image_bounds = cx
            .debug_bounds("agent-output-image")
            .expect("image-only output must not be hidden as a blank assistant message");
        assert!(
            image_bounds.size.width > px(0.) && image_bounds.size.height > px(0.),
            "decoded image must occupy nonzero rendered bounds, got {image_bounds:?}",
        );
    }

    #[gpui::test]
    async fn test_mixed_assistant_content_search_and_copy_preserve_order(cx: &mut TestAppContext) {
        init_test(cx);

        let image = png_image();
        let resource = acp_v1::ContentBlock::Resource(acp_v1::EmbeddedResource::new(
            acp_v1::EmbeddedResourceResource::TextResourceContents(
                acp_v1::TextResourceContents::new(
                    "Resource needle follows the image.",
                    "memory://ordered",
                )
                .mime_type("text/markdown".to_string()),
            ),
        ));
        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![
            acp_v1::SessionUpdate::AgentThoughtChunk(acp_v1::ContentChunk::new(
                "Private needle must not be copied.".into(),
            )),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                "Before needle.".into(),
            )),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(image.clone())),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                "After needle.".into(),
            )),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(image)),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(resource)),
        ]);

        let (conversation_view, cx) =
            setup_full_size_conversation_and_send(connection, "Show mixed content", cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let first_image_bounds = cx
            .debug_bounds("message-content-1-1-1")
            .expect("first mixed-content image should be rendered");
        let second_image_bounds = cx
            .debug_bounds("message-content-1-1-3")
            .expect("second mixed-content image should be rendered");
        for image_bounds in [first_image_bounds, second_image_bounds] {
            assert!(
                image_bounds.size.width > px(0.) && image_bounds.size.height > px(0.),
                "each decoded image must occupy nonzero rendered bounds, got {image_bounds:?}",
            );
        }
        assert!(
            first_image_bounds.origin.y < second_image_bounds.origin.y,
            "images must remain visible in content order: first {first_image_bounds:?}, second {second_image_bounds:?}",
        );

        let markdowns = thread.read_with(cx, |thread, _| {
            let message = thread
                .entries()
                .iter()
                .find_map(|entry| match entry {
                    AgentThreadEntry::AssistantMessage(message) => Some(message),
                    _ => None,
                })
                .expect("assistant message should exist");
            message
                .chunks
                .iter()
                .flat_map(|chunk| match chunk {
                    AssistantMessageChunk::Message { block, .. }
                    | AssistantMessageChunk::Thought { block, .. } => block.markdowns(),
                })
                .cloned()
                .collect::<Vec<_>>()
        });

        let first_text_bounds = cx
            .debug_bounds("message-content-1-1-0")
            .expect("first text content");
        cx.simulate_mouse_down(
            first_text_bounds.center(),
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
        cx.simulate_mouse_up(
            first_text_bounds.center(),
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
        let copy_response = cx
            .debug_bounds("MENU_ITEM-Copy This Agent Response")
            .expect("Copy This Agent Response");
        cx.simulate_click(copy_response.center(), gpui::Modifiers::default());
        let copied = cx
            .update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .expect("assistant response should be copied");
        assert_eq!(
            copied,
            "Before needle.\n\n`Image`\n\nAfter needle.\n\n`Image`\n\nResource needle follows the image."
        );
        assert!(!copied.contains("Private needle"));

        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        let search_bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread search should be open");
        search_bar.update_in(cx, |search_bar, window, cx| {
            search_bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("needle", window, cx);
            });
            search_bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 3);
        for (source, should_be_highlighted) in [
            ("Private needle must not be copied.", false),
            ("Before needle.", true),
            ("After needle.", true),
            ("Resource needle follows the image.", true),
        ] {
            let markdown = markdowns
                .iter()
                .find(|markdown| markdown.read_with(cx, |markdown, _| markdown.source() == source))
                .unwrap_or_else(|| panic!("Markdown entity for {source:?} should exist"));
            assert_eq!(
                markdown.read_with(cx, |markdown, _| !markdown.search_highlights().is_empty()),
                should_be_highlighted,
                "unexpected search highlights for {source:?}",
            );
        }
    }

    #[gpui::test]
    async fn test_message_context_menu_uses_clicked_content(cx: &mut TestAppContext) {
        init_test(cx);
        let acp_v1::ContentBlock::Image(image) = png_image() else {
            panic!("expected image fixture");
        };
        let linked_image = format!(
            "[![second](data:{};base64,{})](https://two.example/)",
            image.mime_type, image.data,
        );
        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                "[first](https://one.example/)".into(),
            )),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(png_image())),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                linked_image.into(),
            )),
        ]);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Show links", cx))
            .await
            .expect("link prompt");
        cx.run_until_parked();

        for (selector, offset, expected) in [
            (
                "message-content-1-0-0",
                point(px(12.), px(8.)),
                "https://one.example/",
            ),
            (
                "message-content-1-0-2",
                point(px(0.5), px(0.5)),
                "https://two.example/",
            ),
        ] {
            let bounds = cx.debug_bounds(selector).expect("content leaf");
            let position = bounds.origin + offset;
            cx.simulate_mouse_down(
                position,
                gpui::MouseButton::Right,
                gpui::Modifiers::default(),
            );
            cx.simulate_mouse_up(
                position,
                gpui::MouseButton::Right,
                gpui::Modifiers::default(),
            );
            let copy = cx.debug_bounds("MENU_ITEM-Copy Link").expect("Copy Link");
            cx.simulate_click(copy.center(), gpui::Modifiers::default());
            let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
            assert_eq!(copied.as_deref(), Some(expected));
        }

        let image = cx
            .debug_bounds("message-content-1-0-1")
            .expect("image leaf");
        cx.simulate_mouse_down(
            image.center(),
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
        cx.simulate_mouse_up(
            image.center(),
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
        assert!(cx.debug_bounds("MENU_ITEM-Copy Link").is_none());
        assert!(
            cx.debug_bounds("MENU_ITEM-Copy This Agent Response")
                .is_some()
        );
    }

    #[gpui::test]
    async fn test_thinking_preview_copies_selected_content(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "thinking_display": "preview" } }"#, cx)
                    .expect("thinking preview settings");
            });
        });

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentThoughtChunk(
            acp_v1::ContentChunk::new("**first**".into()),
        )]);
        let (conversation_view, cx) =
            setup_full_size_conversation_and_send(connection, "Think first", cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update(cx, |view, cx| {
            view.entry_view_state.update(cx, |state, cx| {
                state.auto_expand_streaming_thought(view.thread.read(cx), cx);
            });
            cx.notify();
        });
        cx.run_until_parked();

        for is_constrained in [true, false] {
            if !is_constrained {
                thread_view.update(cx, |view, cx| {
                    view.entry_view_state.update(cx, |state, cx| {
                        state.toggle_thinking_block_expansion((1, 0), cx);
                    });
                    cx.notify();
                });
                cx.run_until_parked();
            }
            thread_view.read_with(cx, |view, cx| {
                assert_eq!(
                    view.entry_view_state
                        .read(cx)
                        .thinking_block_state((1, 0), cx),
                    (true, is_constrained),
                );
            });

            for (menu_item, expected) in [
                ("MENU_ITEM-Copy", "first"),
                ("MENU_ITEM-Copy as Markdown", "**first**"),
            ] {
                let bounds = cx
                    .debug_bounds("message-content-1-0-0")
                    .expect("thinking content");
                let position = bounds.origin + point(px(12.), bounds.size.height / 2.);
                cx.simulate_event(gpui::MouseDownEvent {
                    position,
                    button: gpui::MouseButton::Left,
                    modifiers: gpui::Modifiers::default(),
                    click_count: 2,
                    first_mouse: false,
                });
                cx.simulate_mouse_up(
                    position,
                    gpui::MouseButton::Left,
                    gpui::Modifiers::default(),
                );
                cx.simulate_mouse_down(
                    position,
                    gpui::MouseButton::Right,
                    gpui::Modifiers::default(),
                );
                cx.simulate_mouse_up(
                    position,
                    gpui::MouseButton::Right,
                    gpui::Modifiers::default(),
                );
                let copy = cx
                    .debug_bounds(menu_item)
                    .expect("thinking selection copy command");
                cx.simulate_click(copy.center(), gpui::Modifiers::default());
                let copied =
                    cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
                assert_eq!(copied.as_deref(), Some(expected));
            }
        }
    }

    #[gpui::test]
    async fn test_message_context_menu_copies_selected_content(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new("**first**".into())),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(png_image())),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new("*second*".into())),
        ]);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Show text", cx))
            .await
            .expect("text prompt");
        cx.run_until_parked();

        for (selector, plain, markdown) in [
            ("message-content-1-0-0", "first", "**first**"),
            ("message-content-1-0-2", "second", "*second*"),
        ] {
            for (menu_item, expected) in [
                ("MENU_ITEM-Copy", plain),
                ("MENU_ITEM-Copy as Markdown", markdown),
            ] {
                let bounds = cx.debug_bounds(selector).expect("content leaf");
                let position = bounds.origin + point(px(12.), bounds.size.height / 2.);
                cx.simulate_event(gpui::MouseDownEvent {
                    position,
                    button: gpui::MouseButton::Left,
                    modifiers: gpui::Modifiers::default(),
                    click_count: 2,
                    first_mouse: false,
                });
                cx.simulate_mouse_up(
                    position,
                    gpui::MouseButton::Left,
                    gpui::Modifiers::default(),
                );
                cx.simulate_mouse_down(
                    position,
                    gpui::MouseButton::Right,
                    gpui::Modifiers::default(),
                );
                cx.simulate_mouse_up(
                    position,
                    gpui::MouseButton::Right,
                    gpui::Modifiers::default(),
                );
                let copy = cx.debug_bounds(menu_item).expect("selection copy command");
                cx.simulate_click(copy.center(), gpui::Modifiers::default());
                let copied =
                    cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
                assert_eq!(copied.as_deref(), Some(expected));
            }
        }
    }

    #[gpui::test]
    async fn test_thread_search_includes_expanded_tool_call_content(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("search-tool-content");
        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
            acp_v1::ToolCall::new(
                acp_v1::ToolCallId::new(tool_call_id.0.clone()),
                "Inspect output",
            )
            .kind(acp_v1::ToolKind::Other)
            .status(acp_v1::ToolCallStatus::Completed)
            .content(vec!["Tool output mentions papaya once.".into()]),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Run the tool", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("papaya", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            0,
            "collapsed tool-call content should not be searched",
        );

        thread_view.update(cx, |view, cx| {
            view.entry_view_state.update(cx, |state, _cx| {
                state.expand_tool_call(tool_call_id);
            });
        });
        bar.update_in(cx, |bar, window, cx| {
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            1,
            "expanded tool-call content should be searchable",
        );

        thread
            .update(cx, |thread, cx| {
                thread.handle_session_update(
                    acp_v1::SessionUpdate::ToolCallUpdate(acp_v1::ToolCallUpdate::new(
                        "search-tool-content",
                        acp_v1::ToolCallUpdateFields::new().content(vec![
                            acp_v1::ToolCallContent::Content(acp_v1::Content::new(
                                acp_v1::ContentBlock::Text(acp_v1::TextContent::new(
                                    "Replacement contains mango.",
                                )),
                            )),
                            acp_v1::ToolCallContent::Content(acp_v1::Content::new(
                                acp_v1::ContentBlock::Resource(acp_v1::EmbeddedResource::new(
                                    acp_v1::EmbeddedResourceResource::TextResourceContents(
                                        acp_v1::TextResourceContents::new(
                                            "Resource mango output.",
                                            "tool://replacement",
                                        )
                                        .mime_type("text/markdown".to_string()),
                                    ),
                                )),
                            )),
                        ]),
                    )),
                    cx,
                )
            })
            .expect("tool output replacement should apply");
        cx.run_until_parked();
        cx.executor()
            .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            0,
            "replaced tool output should no longer match the old query",
        );

        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("mango", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            2,
            "all Markdown leaves in replacement tool output should be searchable",
        );

        for (fields, expected_matches) in [
            (
                acp_v1::ToolCallUpdateFields::new()
                    .content(vec![])
                    .raw_output(serde_json::json!("Raw mango")),
                1,
            ),
            (
                acp_v1::ToolCallUpdateFields::new()
                    .raw_output(serde_json::json!("Raw mango mango")),
                2,
            ),
        ] {
            thread
                .update(cx, |thread, cx| {
                    thread.handle_session_update(
                        acp_v1::SessionUpdate::ToolCallUpdate(acp_v1::ToolCallUpdate::new(
                            "search-tool-content",
                            fields,
                        )),
                        cx,
                    )
                })
                .expect("raw output update should apply");
            cx.run_until_parked();
            cx.executor()
                .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
            cx.run_until_parked();
            assert_eq!(
                bar.read_with(cx, |bar, _| bar.match_count()),
                expected_matches,
                "expanded tool search should track the latest raw fallback",
            );
        }
    }

    #[gpui::test]
    async fn test_new_patch_hunk_auto_expands_only_on_creation(cx: &mut TestAppContext) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        cx.update(|cx| {
            AgentSettings::override_global(
                AgentSettings {
                    expand_edit_card: true,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let tool_call_id = acp_v2::ToolCallId::new("new-patch");

        let patch: acp_v2::ToolCallUpdate = serde_json::from_value(json!({
            "toolCallId": "new-patch",
            "title": "Edit file",
            "kind": "edit",
            "content": [{
                "type": "diff",
                "changes": [{"operation": "modify", "path": "/tmp/new-patch"}],
                "patch": {
                    "format": "git_patch",
                    "text": "diff --git a//tmp/new-patch b//tmp/new-patch\n--- a//tmp/new-patch\n+++ b//tmp/new-patch\n@@ -1 +1 @@\n-old patch\n+new patch\n"
                }
            }]
        }))
        .expect("new patch should deserialize");
        thread
            .update(cx, |thread, cx| thread.upsert_wire_tool_call(patch, cx))
            .expect("new patch should apply");
        cx.run_until_parked();

        let (entry_index, hunk_buffer) = thread.read_with(cx, |thread, _| {
            let (entry_index, call) = thread.tool_call(&tool_call_id).expect("new tool exists");
            let [acp_thread::ToolCallContent::DiffPatch { render, .. }] = call.content() else {
                panic!("expected patch content");
            };
            (entry_index, render.files[0].hunks[0].buffer.clone())
        });
        let original_editor = thread_view.read_with(cx, |view, cx| {
            let state = view.entry_view_state.read(cx);
            assert!(state.is_tool_call_expanded(&tool_call_id));
            assert!(
                state.is_tool_call_content_visible(
                    thread
                        .read(cx)
                        .tool_call(&tool_call_id)
                        .expect("tool exists")
                        .1
                )
            );
            state
                .entry(entry_index)
                .and_then(|entry| entry.editor_for_patch_hunk(&hunk_buffer))
                .expect("hunk editor should be renderable")
        });

        thread_view.update(cx, |view, cx| {
            view.entry_view_state.update(cx, |state, _| {
                state.collapse_tool_call(&tool_call_id);
            });
        });
        let metadata: acp_v2::ToolCallUpdate = serde_json::from_value(json!({
            "toolCallId": "new-patch",
            "title": "Renamed edit"
        }))
        .expect("metadata patch should deserialize");
        thread
            .update(cx, |thread, cx| thread.upsert_wire_tool_call(metadata, cx))
            .expect("metadata patch should apply");
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            let state = view.entry_view_state.read(cx);
            assert!(!state.is_tool_call_expanded(&tool_call_id));
            assert_eq!(
                state
                    .entry(entry_index)
                    .and_then(|entry| entry.editor_for_patch_hunk(&hunk_buffer)),
                Some(original_editor),
            );
        });
    }

    #[gpui::test]
    async fn test_awaiting_authorization_searches_visible_patch_content(cx: &mut TestAppContext) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        cx.update(|cx| {
            AgentSettings::override_global(
                AgentSettings {
                    expand_edit_card: false,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let tool_call_id = acp_v2::ToolCallId::new("authorization-patch");
        let patch: acp_v2::ToolCallUpdate = serde_json::from_value(json!({
            "toolCallId": "authorization-patch",
            "title": "Review patch",
            "content": [
                {
                    "type": "diff",
                    "changes": [{"operation": "modify", "path": "/tmp/review"}],
                    "patch": {
                        "format": "git_patch",
                        "text": "diff --git a//tmp/review b//tmp/review\n--- a//tmp/review\n+++ b//tmp/review\n@@ -1 +1 @@\n-review deleted\n+review added\n"
                    }
                },
                {"type": "content", "content": {"type": "text", "text": "Review markdown"}}
            ]
        }))
        .expect("patch should deserialize");
        thread
            .update(cx, |thread, cx| thread.upsert_wire_tool_call(patch, cx))
            .expect("patch should apply");
        cx.run_until_parked();
        let _authorization = thread
            .update(cx, |thread, cx| {
                thread.request_tool_call_authorization(
                    acp_v1::ToolCallUpdate::new(
                        acp_v1::ToolCallId::new(tool_call_id.0.clone()),
                        acp_v1::ToolCallUpdateFields::new(),
                    ),
                    PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
                        "allow-review",
                        "Allow",
                        acp_v2::PermissionOptionKind::AllowOnce,
                    )]),
                    acp_thread::AuthorizationKind::PermissionGrant,
                    cx,
                )
            })
            .expect("authorization should preserve the existing patch");
        cx.run_until_parked();

        let (entry_index, hunk_buffer) = thread.read_with(cx, |thread, _| {
            let (entry_index, call) = thread.tool_call(&tool_call_id).expect("tool exists");
            let request_id = call.authorization_id().expect("authorization exists");
            assert!(thread.permission_request(request_id).is_some());
            let [acp_thread::ToolCallContent::DiffPatch { render, .. }, ..] = call.content() else {
                panic!("expected patch content");
            };
            (entry_index, render.files[0].hunks[0].buffer.clone())
        });
        thread_view.read_with(cx, |view, cx| {
            let state = view.entry_view_state.read(cx);
            assert!(!state.is_tool_call_expanded(&tool_call_id));
            assert!(
                state.is_tool_call_content_visible(
                    thread
                        .read(cx)
                        .tool_call(&tool_call_id)
                        .expect("tool exists")
                        .1
                )
            );
            assert!(
                state
                    .entry(entry_index)
                    .and_then(|entry| entry.editor_for_patch_hunk(&hunk_buffer))
                    .is_some()
            );
        });

        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        let search_bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("search should be open");
        for query in ["review deleted", "review added", "Review markdown"] {
            search_bar.update_in(cx, |bar, window, cx| {
                bar.query_editor.update(cx, |editor, cx| {
                    editor.set_text(query, window, cx);
                });
                bar.update_matches(window, cx);
            });
            cx.run_until_parked();
            assert_eq!(
                search_bar.read_with(cx, |bar, _| bar.match_count()),
                1,
                "{query}"
            );
        }
        assert!(
            search_bar.read_with(cx, |bar, _| bar
                .is_patch_buffer_subscribed(hunk_buffer.entity_id())),
            "visible patch buffer should remain subscribed while awaiting authorization"
        );
    }

    #[gpui::test]
    async fn test_thread_search_tracks_shared_tool_patch_content_and_raw_fallback(
        cx: &mut TestAppContext,
    ) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let tool_call_id = acp_v2::ToolCallId::new("shared-search-tool");

        let patch: acp_v2::ToolCallUpdate = serde_json::from_value(json!({
            "toolCallId": "shared-search-tool",
            "title": "Inspect output",
            "status": "completed",
            "content": [{
                "type": "content",
                "content": {"type": "text", "text": "Structured papaya output"}
            }],
            "rawOutput": "Raw mango output"
        }))
        .expect("initial tool patch should deserialize");
        thread
            .update(cx, |thread, cx| thread.upsert_wire_tool_call(patch, cx))
            .expect("initial tool patch should apply");
        cx.run_until_parked();

        let original_index = thread.read_with(cx, |thread, _| {
            let (index, call) = thread
                .tool_call(&tool_call_id)
                .expect("tool call should exist");
            assert_eq!(call.content().len(), 1);
            index
        });

        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        let search_bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread search should be open");
        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("papaya", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 0);

        thread_view.update(cx, |view, cx| {
            view.entry_view_state.update(cx, |state, _| {
                state.expand_tool_call(tool_call_id.clone());
            });
        });
        search_bar.update_in(cx, |bar, window, cx| bar.update_matches(window, cx));
        cx.run_until_parked();
        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 1);

        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("mango", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            search_bar.read_with(cx, |bar, _| bar.match_count()),
            0,
            "structured content should hide the raw fallback",
        );

        let patch: acp_v2::ToolCallUpdate = serde_json::from_value(json!({
            "toolCallId": "shared-search-tool",
            "content": [{
                "type": "diff",
                "changes": [{"operation": "modify", "path": "/tmp/output"}],
                "patch": {
                    "format": "git_patch",
                    "text": "diff --git a//tmp/output b//tmp/output\n--- a//tmp/output\n+++ b//tmp/output\n@@ -1 +1 @@\n-old output\n+durian patch\n"
                }
            }]
        }))
        .expect("diff patch should deserialize");
        thread
            .update(cx, |thread, cx| thread.upsert_wire_tool_call(patch, cx))
            .expect("diff patch should apply");
        cx.run_until_parked();
        cx.executor()
            .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
        cx.run_until_parked();
        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 0);

        thread.read_with(cx, |thread, _| {
            let (index, call) = thread
                .tool_call(&tool_call_id)
                .expect("tool call should exist");
            assert_eq!(
                index, original_index,
                "patches must reuse the existing tool row"
            );
            assert!(matches!(
                call.content(),
                [acp_thread::ToolCallContent::DiffPatch { source, .. }]
                    if source
                        .patch
                        .as_ref()
                        .is_some_and(|patch| patch.text.contains("durian patch"))
            ));
        });
        let hunk_buffer = thread_view.read_with(cx, |view, cx| {
            let (_, call) = thread
                .read(cx)
                .tool_call(&tool_call_id)
                .expect("tool exists");
            let [acp_thread::ToolCallContent::DiffPatch { render, .. }] = call.content() else {
                panic!("expected a structured patch");
            };
            assert_eq!(render.files.len(), 1);
            assert_eq!(render.files[0].hunks.len(), 1);
            let hunk = &render.files[0].hunks[0];
            assert_eq!(hunk.header.to_string(), "@@ -1 +1 @@");
            let editor = view
                .entry_view_state
                .read(cx)
                .entry(original_index)
                .and_then(|entry| entry.editor_for_patch_hunk(&hunk.buffer))
                .expect("patch hunk editor");
            assert!(editor.read(cx).read_only(cx));
            assert!(
                editor
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text()
                    .contains("durian patch")
            );
            assert!(
                editor
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text()
                    .contains("old output"),
                "expanded patch text must include deleted lines",
            );
            assert!(
                editor
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .diff_hunks()
                    .next()
                    .is_some(),
                "patch hunk should render as an inline diff",
            );
            hunk.buffer.clone()
        });
        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("durian patch", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 1);

        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("old output", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 1);
        search_bar.update_in(cx, |bar, window, cx| {
            bar.select_next_match(&super::thread_search_bar::SelectNextThreadMatch, window, cx);
        });
        let selected_text = thread_view.update(cx, |view, cx| {
            let editor = view
                .entry_view_state
                .read(cx)
                .entry(original_index)
                .and_then(|entry| entry.editor_for_patch_hunk(&hunk_buffer))
                .expect("patch hunk editor");
            editor.update(cx, |editor, cx| {
                let selection = editor.selections.newest_anchor().range();
                editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text_for_range(selection)
                    .collect::<String>()
            })
        });
        assert_eq!(selected_text, "old output");

        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("durian patch", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        search_bar.update_in(cx, |bar, window, cx| {
            bar.select_next_match(&super::thread_search_bar::SelectNextThreadMatch, window, cx);
        });
        let selected_text = thread_view.update(cx, |view, cx| {
            let editor = view
                .entry_view_state
                .read(cx)
                .entry(original_index)
                .and_then(|entry| entry.editor_for_patch_hunk(&hunk_buffer))
                .expect("patch hunk editor");
            editor.update(cx, |editor, cx| {
                let selection = editor.selections.newest_anchor().range();
                editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text_for_range(selection)
                    .collect::<String>()
            })
        });
        assert_eq!(selected_text, "durian patch");

        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("late deleted", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 0);

        let (delayed_diff, finish_diff) = cx.update(|_, cx| {
            let mut source_buffer = None;
            hunk_buffer
                .read(cx)
                .for_each_buffer(&mut |buffer| source_buffer = Some(buffer.clone()));
            let source_buffer = source_buffer.expect("patch hunk source buffer");
            let snapshot = source_buffer.read(cx).snapshot();
            let delayed_diff = cx.new(|cx| BufferDiff::new(&snapshot, None, None, cx));
            let finish_diff = delayed_diff.update(cx, |diff, cx| {
                diff.set_base_text(Some(Arc::from("late deleted\n")), snapshot.text, cx)
            });
            (delayed_diff, finish_diff)
        });
        finish_diff.await;
        cx.update(|_, cx| {
            hunk_buffer.update(cx, |buffer, cx| {
                buffer.add_diff(delayed_diff, cx);
                buffer.set_all_diff_hunks_expanded(cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            search_bar.read_with(cx, |bar, _| bar.match_count()),
            0,
            "the active query should await the patch buffer's debounced refresh",
        );
        cx.executor()
            .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
        cx.run_until_parked();
        let expected_start = cx.read(|cx| {
            hunk_buffer
                .read(cx)
                .snapshot(cx)
                .text()
                .find("late deleted")
                .expect("deleted text should appear in the expanded diff")
        });
        assert_eq!(
            search_bar.read_with(cx, |bar, _| bar.match_source_ranges()),
            vec![expected_start..expected_start + "late deleted".len()],
        );
        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("durian patch", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        let expected_start = cx.read(|cx| {
            hunk_buffer
                .read(cx)
                .snapshot(cx)
                .text()
                .find("durian patch")
                .expect("new text should follow the deleted diff rows")
        });
        assert_eq!(
            search_bar.read_with(cx, |bar, _| bar.match_source_ranges()),
            vec![expected_start..expected_start + "durian patch".len()],
        );
        thread_view.read_with(cx, |view, cx| {
            let editor = view
                .entry_view_state
                .read(cx)
                .entry(original_index)
                .and_then(|entry| entry.editor_for_patch_hunk(&hunk_buffer))
                .expect("patch hunk editor should still be displayed");
            assert!(editor.read(cx).read_only(cx));
        });

        let patch: acp_v2::ToolCallUpdate = serde_json::from_value(json!({
            "toolCallId": "shared-search-tool",
            "content": null
        }))
        .expect("clear patch should deserialize");
        thread
            .update(cx, |thread, cx| thread.upsert_wire_tool_call(patch, cx))
            .expect("clear patch should apply");
        cx.run_until_parked();
        cx.executor()
            .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
        cx.run_until_parked();
        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 0);
        thread_view.read_with(cx, |view, cx| {
            assert!(
                view.entry_view_state
                    .read(cx)
                    .entry(original_index)
                    .and_then(|entry| entry.editor_for_patch_hunk(&hunk_buffer))
                    .is_none(),
                "clearing a patch must discard its hunk editor",
            );
        });
        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("durian patch", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 0);

        thread.read_with(cx, |thread, _| {
            let (index, call) = thread
                .tool_call(&tool_call_id)
                .expect("tool call should exist");
            assert_eq!(index, original_index);
            assert_eq!(
                call.content().len(),
                1,
                "clearing content restores raw output"
            );
        });
        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("mango", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(search_bar.read_with(cx, |bar, _| bar.match_count()), 1);
    }

    #[gpui::test]
    async fn test_thread_search_refreshes_appended_historical_tool_content(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let tool_call_id = acp_v2::ToolCallId::new("historical-chunks");
        let later_tool_call_id = acp_v2::ToolCallId::new("later-tool");
        for (id, text) in [
            ("historical-chunks", "Original mango output"),
            ("later-tool", "Unchanged later output"),
        ] {
            thread
                .update(cx, |thread, cx| {
                    thread.upsert_wire_tool_call(
                        acp_v2::ToolCallUpdate::new(id)
                            .title("Inspect output")
                            .status(acp_v2::ToolCallStatus::Completed)
                            .content(vec![text.into()]),
                        cx,
                    )
                })
                .expect("tool patch should apply");
        }
        cx.run_until_parked();
        let (original_index, original_markdown, later_index, entry_count) =
            thread.read_with(cx, |thread, _| {
                let (index, call) = thread.tool_call(&tool_call_id).expect("historical tool");
                let (later_index, _) = thread
                    .tool_call(&later_tool_call_id)
                    .expect("interleaved later tool");
                assert!(index < later_index);
                (
                    index,
                    call.content()
                        .first()
                        .expect("original output")
                        .markdown()
                        .expect("original Markdown")
                        .clone(),
                    later_index,
                    thread.entries().len(),
                )
            });
        thread_view.update_in(cx, |view, window, cx| {
            view.entry_view_state.update(cx, |state, _| {
                state.expand_tool_call(tool_call_id.clone());
                state.expand_tool_call(later_tool_call_id.clone());
            });
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        let search_bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread search should be open");
        search_bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("mango", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            search_bar.read_with(cx, |bar, _| bar.match_source_ranges()),
            vec![9..14],
        );
        thread
            .update(cx, |thread, cx| {
                thread.append_tool_call_content_chunk(
                    acp_v2::ToolCallContentChunk::new("historical-chunks", " New mango chunk"),
                    cx,
                )
            })
            .expect("chunk should append to the historical tool");
        cx.run_until_parked();
        cx.executor()
            .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
        cx.run_until_parked();
        assert_eq!(
            search_bar.read_with(cx, |bar, _| bar.match_source_ranges()),
            vec![9..14, 26..31],
            "the active query must refresh without an explicit update_matches",
        );
        thread.read_with(cx, |thread, cx| {
            assert_eq!(thread.entries().len(), entry_count);
            let (index, call) = thread.tool_call(&tool_call_id).expect("historical tool");
            assert_eq!(index, original_index);
            let [original] = call.content() else {
                panic!("expected the chunk to continue the original output");
            };
            assert_eq!(original.markdown(), Some(&original_markdown));
            let original_markdown = original_markdown.read(cx);
            assert_eq!(
                original_markdown.source(),
                "Original mango output New mango chunk"
            );
            assert_eq!(original_markdown.search_highlights(), &[9..14, 26..31]);
            let (index, later_call) = thread.tool_call(&later_tool_call_id).expect("later tool");
            assert_eq!(index, later_index);
            let [later_content] = later_call.content() else {
                panic!("appending to the older tool must leave the later tool unchanged");
            };
            let later_markdown = later_content.markdown().expect("later Markdown").read(cx);
            assert_eq!(later_markdown.source(), "Unchanged later output");
            assert!(later_markdown.search_highlights().is_empty());
        });
    }

    #[gpui::test]
    async fn test_thread_search_scrolls_to_later_user_message_match(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("First reply, no fruit here.".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("First question", cx))
            .await
            .unwrap();
        cx.run_until_parked();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Second reply, still no fruit.".into()),
        )]);
        thread
            .update(cx, |thread, cx| thread.send_raw("Where is the papaya?", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        let papaya_entry_ix = thread.read_with(cx, |thread, _| {
            thread
                .entries()
                .iter()
                .rposition(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
                .expect("a user message entry should exist")
        });

        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();
        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("papaya", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        bar.read_with(cx, |bar, _| {
            assert_eq!(
                bar.match_count(),
                1,
                "only the second user message matches 'papaya'"
            );
        });

        thread_view.read_with(cx, |view, _| {
            assert_eq!(
                view.list_state.logical_scroll_top().item_ix,
                papaya_entry_ix,
                "list should scroll to the user-message entry that owns the match",
            );
        });
    }

    /// Passive rescans (streaming updates, unrelated expansion toggles, query
    /// refinement) must not yank the list back to the active match.
    #[gpui::test]
    async fn test_thread_search_passive_rescan_preserves_scroll(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("First reply, no fruit here.".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("First question", cx))
            .await
            .unwrap();
        cx.run_until_parked();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Second reply, still no fruit.".into()),
        )]);
        thread
            .update(cx, |thread, cx| thread.send_raw("Where is the papaya?", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        let papaya_entry_ix = thread.read_with(cx, |thread, _| {
            thread
                .entries()
                .iter()
                .rposition(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
                .expect("a user message entry should exist")
        });

        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();
        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("papaya", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        // The initial query activates (and scrolls to) the only match.
        thread_view.read_with(cx, |view, _| {
            assert_eq!(
                view.list_state.logical_scroll_top().item_ix,
                papaya_entry_ix,
            );
        });

        // Simulate the user scrolling elsewhere, then a passive rescan re-running
        // the matcher while the same hit stays active.
        thread_view.update(cx, |view, _| {
            view.list_state.scroll_to(gpui::ListOffset {
                item_ix: 0,
                offset_in_item: gpui::px(0.),
            });
        });
        bar.update_in(cx, |bar, window, cx| {
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        thread_view.read_with(cx, |view, _| {
            assert_eq!(
                view.list_state.logical_scroll_top().item_ix,
                0,
                "a passive rescan must not scroll back to the active match",
            );
        });
    }

    #[gpui::test]
    async fn test_thread_search_dismiss_clears_highlights(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Mango is a tropical fruit.".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());

        thread
            .update(cx, |thread, cx| thread.send_raw("Tell me about mango", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .unwrap();
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("mango", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        let entries = thread.read_with(cx, |thread, _| thread.entries().len());
        assert!(entries > 0);

        bar.update(cx, |bar, cx| bar.clear_highlights(cx));
        cx.run_until_parked();

        bar.read_with(cx, |bar, _| {
            assert_eq!(bar.match_count(), 0);
            assert!(bar.active_match_index().is_none());
        });
    }

    #[gpui::test]
    async fn test_thread_search_release_clears_markdown_highlights(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Mango is a tropical fruit.".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Tell me about mango", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let assistant_markdown = thread.read_with(cx, |thread, _| {
            thread
                .entries()
                .iter()
                .find_map(|entry| match entry {
                    AgentThreadEntry::AssistantMessage(message) => {
                        message.chunks.iter().find_map(|chunk| match chunk {
                            AssistantMessageChunk::Message { block, .. } => {
                                block.markdowns().next().cloned()
                            }
                            AssistantMessageChunk::Thought { .. } => None,
                        })
                    }
                    _ => None,
                })
                .expect("assistant message should have markdown")
        });

        let entry_view_state = active_thread(&conversation_view, cx)
            .read_with(cx, |view, _| view.entry_view_state.clone());
        let on_activate_match: Arc<dyn Fn(usize, &mut Window, &mut App)> = Arc::new(|_, _, _| {});
        let bar = cx.update(|window, cx| {
            cx.new(|cx| {
                super::thread_search_bar::ThreadSearchBar::new(
                    thread.clone(),
                    entry_view_state,
                    on_activate_match,
                    window,
                    cx,
                )
            })
        });

        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("mango", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        assert!(
            assistant_markdown
                .read_with(cx, |markdown, _| !markdown.search_highlights().is_empty()),
            "search should have highlighted the assistant markdown before release",
        );

        drop(bar);
        cx.update(|_, _| {});
        cx.run_until_parked();

        assert!(
            assistant_markdown.read_with(cx, |markdown, _| markdown.search_highlights().is_empty()),
            "releasing the search bar should clear retained markdown highlights",
        );
    }

    #[gpui::test]
    async fn test_thread_search_highlights_expanded_compaction_details(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        let search_bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread search bar should be open");
        let source_json = json!([
            {
                "type": "text",
                "text": "Retained summary",
                "_meta": {"origin": {"parts": ["context", {"revision": 1}]}}
            },
            {
                "type": "resource",
                "resource": {
                    "text": "retained resource details",
                    "uri": "summary://context",
                    "mimeType": "text/markdown",
                    "_meta": {"snapshot": {"revision": 2}}
                },
                "_meta": {"origin": {"kind": "summary"}}
            },
            {
                "type": "_future_summary",
                "payload": {"nested": [1, {"value": "original"}]},
                "_meta": {"origin": {"kind": "future"}}
            }
        ]);
        let source: Vec<acp_v2::ContentBlock> =
            serde_json::from_value(source_json.clone()).expect("valid shared summary content");

        for (update, query, expected_source) in [
            (
                acp_v2::CompactionUpdate::new("failed")
                    .status(acp_v2::CompactionStatus::Failed)
                    .error("model *still* unavailable <details>"),
                "model *still* unavailable <details>",
                Vec::new(),
            ),
            (
                acp_v2::CompactionUpdate::new("completed")
                    .status(acp_v2::CompactionStatus::Completed)
                    .summary(source.clone()),
                "retained resource details",
                source,
            ),
        ] {
            let compaction_id = update.compaction_id.clone();
            let status = update.status.clone();
            let is_error = expected_source.is_empty();
            thread.update(cx, |thread, cx| {
                thread.upsert_context_compaction_update(update, cx);
            });
            cx.run_until_parked();

            let (entry_index, markdown) = thread.read_with(cx, |thread, cx| {
                let (entry_index, entry) = thread
                    .entries()
                    .iter()
                    .enumerate()
                    .next_back()
                    .expect("compaction entry should exist");
                let AgentThreadEntry::ContextCompaction(compaction) = entry else {
                    panic!("expected a compaction entry");
                };
                assert_eq!(compaction.summary.source_blocks(), expected_source);
                if !is_error {
                    assert_eq!(
                        serde_json::to_value(compaction.summary.source_blocks())
                            .expect("serializable shared summary"),
                        source_json
                    );
                }
                let markdown = compaction
                    .summary
                    .markdowns()
                    .chain(compaction.error.iter())
                    .find(|markdown| markdown.read(cx).source().contains(query))
                    .expect("compaction should retain searchable details")
                    .clone();
                (entry_index, markdown)
            });
            thread_view.update_in(cx, |view, window, cx| {
                view.toggle_compaction_expansion(entry_index, window, cx);
            });
            search_bar.update_in(cx, |search_bar, window, cx| {
                search_bar.query_editor.update(cx, |editor, cx| {
                    editor.set_text(query, window, cx);
                });
                search_bar.update_matches(window, cx);
            });
            cx.run_until_parked();

            search_bar.read_with(cx, |search_bar, _| {
                assert_eq!(search_bar.match_count(), 1);
                assert_eq!(search_bar.active_match_index(), Some(0));
            });
            assert!(
                markdown.read_with(cx, |markdown, _| !markdown.search_highlights().is_empty()),
                "the visible compaction details should be highlighted",
            );

            let replacement_query = "updated searchable details";
            let replacement_source = if is_error {
                Vec::new()
            } else {
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    replacement_query,
                ))]
            };
            let replacement =
                acp_v2::CompactionUpdate::new(compaction_id.clone()).status(status.clone());
            let replacement = if is_error {
                replacement.error(replacement_query)
            } else {
                replacement.summary(replacement_source.clone())
            };
            thread.update(cx, |thread, cx| {
                thread.upsert_context_compaction_update(replacement, cx);
            });
            cx.run_until_parked();
            cx.executor()
                .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
            cx.run_until_parked();
            assert_eq!(
                search_bar.read_with(cx, |search_bar, _| search_bar.match_count()),
                0,
                "replacement should refresh search without changing the query"
            );
            assert!(markdown.read_with(cx, |markdown, _| markdown.search_highlights().is_empty()));
            let replacement_markdown = thread.read_with(cx, |thread, cx| {
                let AgentThreadEntry::ContextCompaction(compaction) = thread
                    .entries()
                    .get(entry_index)
                    .expect("compaction entry should remain")
                else {
                    panic!("replacement should retain the compaction entry");
                };
                assert_eq!(compaction.summary.source_blocks(), replacement_source);
                compaction
                    .summary
                    .markdowns()
                    .chain(compaction.error.iter())
                    .find(|markdown| markdown.read(cx).source().as_ref() == replacement_query)
                    .expect("replacement should have searchable details")
                    .clone()
            });
            search_bar.update_in(cx, |search_bar, window, cx| {
                search_bar.query_editor.update(cx, |editor, cx| {
                    editor.set_text(replacement_query, window, cx);
                });
                search_bar.update_matches(window, cx);
            });
            cx.run_until_parked();
            assert_eq!(
                search_bar.read_with(cx, |search_bar, _| search_bar.match_count()),
                1
            );
            assert!(replacement_markdown.read_with(cx, |markdown, _| {
                !markdown.search_highlights().is_empty()
            }));

            thread_view.update_in(cx, |view, window, cx| {
                view.toggle_compaction_expansion(entry_index, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(
                search_bar.read_with(cx, |search_bar, _| search_bar.match_count()),
                0
            );
            assert!(replacement_markdown.read_with(cx, |markdown, _| {
                markdown.search_highlights().is_empty()
            }));

            thread_view.update_in(cx, |view, window, cx| {
                view.toggle_compaction_expansion(entry_index, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(
                search_bar.read_with(cx, |search_bar, _| search_bar.match_count()),
                1
            );
            thread.update(cx, |thread, cx| {
                thread.upsert_context_compaction_update(
                    acp_v2::CompactionUpdate::new(compaction_id)
                        .status(status)
                        .summary(None::<Vec<acp_v2::ContentBlock>>)
                        .error(None::<String>),
                    cx,
                );
            });
            cx.run_until_parked();
            cx.executor()
                .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
            cx.run_until_parked();
            thread.read_with(cx, |thread, _| {
                let AgentThreadEntry::ContextCompaction(compaction) = thread
                    .entries()
                    .get(entry_index)
                    .expect("compaction entry should remain")
                else {
                    panic!("clearing details should retain the compaction entry");
                };
                assert!(compaction.summary.source_blocks().is_empty());
                assert_eq!(compaction.summary.blocks().len(), 0);
                assert!(compaction.error.is_none());
            });
            assert_eq!(
                search_bar.read_with(cx, |search_bar, _| search_bar.match_count()),
                0,
                "clearing visible details should refresh search"
            );
            assert!(replacement_markdown.read_with(cx, |markdown, _| {
                markdown.search_highlights().is_empty()
            }));
        }
    }

    #[gpui::test]
    async fn test_thread_search_tracks_tool_name_fallback(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        let search_bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread search should be open");
        search_bar.update_in(cx, |search_bar, window, cx| {
            search_bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("mcp__search_tool", window, cx);
            });
            search_bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        for (update, expected_count) in [
            (
                acp_v1::SessionUpdate::ToolCall(
                    acp_v1::ToolCall::new("tool", "")
                        .name("mcp__search_tool")
                        .status(acp_v1::ToolCallStatus::Completed),
                ),
                1,
            ),
            (
                acp_v1::SessionUpdate::ToolCallUpdate(acp_v1::ToolCallUpdate::new(
                    "tool",
                    acp_v1::ToolCallUpdateFields::new().title("Reading **file**"),
                )),
                0,
            ),
            (
                acp_v1::SessionUpdate::ToolCallUpdate(acp_v1::ToolCallUpdate::new(
                    "tool",
                    acp_v1::ToolCallUpdateFields::new().title("\n\t "),
                )),
                1,
            ),
        ] {
            thread
                .update(cx, |thread, cx| thread.handle_session_update(update, cx))
                .expect("tool update should apply");
            cx.run_until_parked();
            cx.executor()
                .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
            cx.run_until_parked();
            assert_eq!(
                search_bar.read_with(cx, |search_bar, _| search_bar.match_count()),
                expected_count
            );
            thread.read_with(cx, |thread, cx| {
                let (_, call) = thread
                    .tool_call(&acp_v2::ToolCallId::new("tool"))
                    .expect("tool call should exist");
                assert_eq!(
                    !call.label.read(cx).search_highlights().is_empty(),
                    expected_count > 0
                );
            });
        }
    }

    #[gpui::test]
    async fn test_thread_search_refreshes_on_new_thread_entry(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("First reply mentions banana once.".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Tell me about banana", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("banana", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        let count_before = bar.read_with(cx, |bar, _| bar.match_count());
        assert!(
            count_before >= 2,
            "expected at least two initial matches, got {count_before}",
        );

        bar.update_in(cx, |bar, window, cx| {
            bar.select_next_match(&super::thread_search_bar::SelectNextThreadMatch, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.active_match_index()),
            Some(1),
            "setup precondition: second match should be active before the refresh",
        );

        // Advance past the debounced thread-update rescan.
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Banana banana: two more banana hits here.".into()),
        )]);
        thread
            .update(cx, |thread, cx| thread.send_raw("More banana please", cx))
            .await
            .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
        cx.run_until_parked();

        let (count_after, active_after) =
            bar.read_with(cx, |bar, _| (bar.match_count(), bar.active_match_index()));
        assert!(
            count_after > count_before,
            "thread subscription should refresh matches after new content \
             streamed in: before={count_before}, after={count_after}",
        );
        assert_eq!(
            active_after,
            Some(1),
            "refreshing matches should preserve the active result when it still exists",
        );
    }

    #[gpui::test]
    async fn test_thread_search_refreshes_older_keyed_assistant_snapshot(cx: &mut TestAppContext) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| {
                thread.upsert_assistant_message(
                    acp_v2::AgentMessage::new("older-answer").content(vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new("Old papaya answer")),
                    ]),
                    cx,
                )
            })
            .expect("initial keyed answer");
        cx.run_until_parked();
        thread
            .update(cx, |thread, cx| {
                thread.upsert_user_message(
                    acp_v2::UserMessage::new("later-user").content(vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new("Later question")),
                    ]),
                    cx,
                )
            })
            .expect("later keyed user message");
        cx.run_until_parked();

        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();
        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread search bar");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("papaya", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(bar.read_with(cx, |bar, _| bar.match_count()), 1);

        thread
            .update(cx, |thread, cx| {
                thread.upsert_assistant_message(
                    acp_v2::AgentMessage::new("older-answer").content(vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new("New mango answer")),
                    ]),
                    cx,
                )
            })
            .expect("replace older assistant snapshot");
        cx.run_until_parked();
        cx.executor()
            .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            0,
            "old content should disappear from search without changing the query",
        );
        thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread.entries().len(),
                2,
                "snapshot must update the older row"
            );
            assert!(matches!(
                thread.entries().first(),
                Some(AgentThreadEntry::AssistantMessage(_))
            ));
            assert!(matches!(
                thread.entries().get(1),
                Some(AgentThreadEntry::UserMessage(_))
            ));
        });

        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("mango", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            1,
            "replacement content in the older row should be searchable",
        );

        thread
            .update(cx, |thread, cx| {
                thread.upsert_assistant_message(
                    acp_v2::AgentMessage::new("older-answer")
                        .content(None::<Vec<acp_v2::ContentBlock>>),
                    cx,
                )
            })
            .expect("clear older assistant snapshot");
        cx.run_until_parked();
        cx.executor()
            .advance_clock(super::thread_search_bar::SEARCH_UPDATE_DEBOUNCE * 2);
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            0,
            "cleared snapshot should remove the replacement match",
        );
    }

    /// Regression test for re-entering `ThreadView` during search navigation.
    #[gpui::test]
    async fn test_thread_search_select_next_from_thread_view_update_does_not_panic(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new(
                "Banana banana banana, the banana fits the banana bread.".into(),
            ),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Need banana help", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("banana", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        let initial_match_count = bar.read_with(cx, |bar, _| bar.match_count());
        assert!(
            initial_match_count >= 2,
            "setup precondition: expected at least 2 matches, got {}",
            initial_match_count,
        );

        thread_view.update_in(cx, |view, window, cx| {
            let bar = view
                .thread_search_bar
                .clone()
                .expect("bar should still be set");
            bar.update(cx, |bar, cx| {
                bar.select_next_match(&super::thread_search_bar::SelectNextThreadMatch, window, cx);
            });
        });
        cx.run_until_parked();

        let active_after = bar.read_with(cx, |bar, _| bar.active_match_index());
        assert_eq!(
            active_after,
            Some(1),
            "select_next_match should have advanced from match 0 to match 1",
        );
    }

    /// Past user-message hits must be painted on the inner `Editor`.
    #[gpui::test]
    async fn test_thread_search_highlights_user_message_editor(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Sure, I can help with that.".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| {
                thread.send_raw("Where do I find a kumquat?", cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("kumquat", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        let match_count = bar.read_with(cx, |bar, _| bar.match_count());
        assert_eq!(
            match_count, 1,
            "expected exactly one match for 'kumquat' (in the user message)",
        );

        let user_message_editor = thread_view.read_with(cx, |view, cx| {
            view.entry_view_state
                .read(cx)
                .entry(0)
                .and_then(|entry| entry.message_editor())
                .map(|message_editor| message_editor.read(cx).editor().clone())
                .expect("entry 0 should be a user message with a message editor")
        });
        let has_highlight = user_message_editor.read_with(cx, |editor, _cx| {
            editor.has_background_highlights(editor::HighlightKey::BufferSearchHighlights)
        });
        assert!(
            has_highlight,
            "user message editor should carry BufferSearchHighlights after the bar's matcher ran",
        );

        bar.update(cx, |bar, cx| bar.clear_highlights(cx));
        cx.run_until_parked();
        let has_highlight_after_clear = user_message_editor.read_with(cx, |editor, _cx| {
            editor.has_background_highlights(editor::HighlightKey::BufferSearchHighlights)
        });
        assert!(
            !has_highlight_after_clear,
            "clear_highlights should remove the editor-backed highlights",
        );
    }

    /// `editor::Cancel` should dismiss thread search before reaching workspace handlers.
    #[gpui::test]
    async fn test_thread_search_editor_cancel_dismisses_bar(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let visible_before = thread_view.read_with(cx, |view, _| view.thread_search_visible);
        assert!(
            visible_before,
            "search bar should be visible after toggle_search"
        );

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("bar should be set");
        let query_focus = bar.read_with(cx, |bar, cx| bar.query_editor.focus_handle(cx));
        cx.update(|window, cx| {
            window.focus(&query_focus, cx);
        });
        cx.run_until_parked();

        conversation_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(editor::actions::Cancel.boxed_clone(), cx);
        });
        cx.run_until_parked();

        let visible_after = thread_view.read_with(cx, |view, _| view.thread_search_visible);
        assert!(
            !visible_after,
            "editor::Cancel should have dismissed the bar before reaching the workspace",
        );
    }

    /// JetBrains keymaps route Shift+Enter through `editor::NewlineBelow`.
    #[gpui::test]
    async fn test_thread_search_shift_enter_navigates_with_jetbrains_keymap(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            // Load both the default binding and the conflicting base keymap.
            search::init(cx);

            let mut default_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-linux.json",
                cx,
            )
            .unwrap();
            for binding in &mut default_bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(default_bindings);

            let mut jetbrains_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/linux/jetbrains.json",
                cx,
            )
            .unwrap();
            for binding in &mut jetbrains_bindings {
                binding.set_meta(settings::KeybindSource::Base.meta());
            }
            cx.bind_keys(jetbrains_bindings);
        });

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new(
                "Banana banana banana, multiple banana mentions in this reply.".into(),
            ),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Need banana help", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");

        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("banana", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        let initial_count = bar.read_with(cx, |bar, _| bar.match_count());
        assert!(
            initial_count >= 2,
            "test precondition: need ≥2 matches across the thread, got {}",
            initial_count,
        );
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.active_match_index()),
            Some(0),
            "first match should be active after the bar populates its match list",
        );

        let query_focus = bar.read_with(cx, |bar, cx| bar.query_editor.focus_handle(cx));
        cx.update(|window, cx| {
            window.focus(&query_focus, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                query_focus.contains_focused(window, cx),
                "query editor must be focused before simulating shift-enter",
            );
        });

        cx.simulate_keystrokes("shift-enter");
        cx.run_until_parked();

        let query_text_after = bar.read_with(cx, |bar, cx| bar.query_editor.read(cx).text(cx));
        assert!(
            !query_text_after.contains('\n'),
            "shift-enter must not insert a newline into the query buffer; got {:?}",
            query_text_after,
        );

        let active_after = bar.read_with(cx, |bar, _| bar.active_match_index());
        assert_eq!(
            active_after,
            Some(initial_count - 1),
            "shift-enter should have wrapped active match from 0 to {} (got {:?})",
            initial_count - 1,
            active_after,
        );
    }

    /// `f3`/`shift-f3` are bound in the broad `AcpThread` context (like buffer
    /// search's pane-level `cmd-g`), so they must navigate matches even when
    /// focus is outside the search bar.
    #[gpui::test]
    async fn test_thread_search_navigates_from_outside_search_bar(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            search::init(cx);
            let mut default_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                "keymaps/default-linux.json",
                cx,
            )
            .unwrap();
            for binding in &mut default_bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(default_bindings);
        });

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new(
                "Banana banana banana, multiple banana mentions in this reply.".into(),
            ),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let thread =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("Need banana help", cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();

        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("thread_search_bar should be set after toggle_search");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("banana", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();

        let initial_count = bar.read_with(cx, |bar, _| bar.match_count());
        assert!(
            initial_count >= 2,
            "test precondition: need ≥ 2 matches, got {}",
            initial_count,
        );
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.active_match_index()),
            Some(0)
        );

        // Move focus out of the search bar, back into the thread view itself.
        let thread_focus = thread_view.read_with(cx, |view, cx| view.focus_handle(cx));
        cx.update(|window, cx| window.focus(&thread_focus, cx));
        cx.run_until_parked();
        cx.update(|window, cx| {
            let bar_focused = bar.read_with(cx, |bar, cx| {
                bar.query_editor
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            });
            assert!(!bar_focused, "search bar must not be focused for this test");
        });

        cx.simulate_keystrokes("f3");
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.active_match_index()),
            Some(1),
            "f3 from outside the bar should advance to the next match",
        );

        cx.simulate_keystrokes("shift-f3");
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.active_match_index()),
            Some(0),
            "shift-f3 from outside the bar should return to the previous match",
        );
    }

    #[gpui::test]
    async fn test_message_editing_cancel(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Response".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Original message to edit", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        let user_message_editor = conversation_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                None
            );

            view.active_thread()
                .map(|active| &active.read(cx).entry_view_state)
                .as_ref()
                .unwrap()
                .read(cx)
                .entry(0)
                .unwrap()
                .message_editor()
                .unwrap()
                .clone()
        });

        // Focus
        cx.focus(&user_message_editor);
        conversation_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                Some(0)
            );
        });

        // Edit
        user_message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Edited message content", window, cx);
        });

        // Cancel
        user_message_editor.update_in(cx, |_editor, window, cx| {
            window.dispatch_action(Box::new(editor::actions::Cancel), cx);
        });

        conversation_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                None
            );
        });

        user_message_editor.read_with(cx, |editor, cx| {
            assert_eq!(editor.text(cx), "Original message to edit");
        });
    }

    #[gpui::test]
    async fn test_v2_regenerate_waits_for_rewind_before_resending(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| cx.update_flags(false, vec!["acp-beta".into()]));
        let connection = StubAgentConnection::new()
            .with_supports_truncate(false)
            .with_receipt_submissions(true);
        let (conversation, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation.clone(), cx);
        let view = active_thread(&conversation, cx);
        let thread = view.read_with(cx, |view, _| view.thread.clone());
        thread.update(cx, |thread, cx| {
            thread
                .upsert_assistant_message(
                    acp_v2::AgentMessage::new("earlier").content(vec!["Earlier".into()]),
                    cx,
                )
                .expect("previous reply");
        });
        thread.update(cx, |thread, cx| {
            thread
                .upsert_user_message(
                    acp_v2::UserMessage::new("prompt").content(vec!["Original".into()]),
                    cx,
                )
                .expect("prompt");
            thread.apply_cursor_update(
                acp_v2::CursorUpdate::new("cursor").anchor(acp_v2::CursorAnchor::AgentMessage(
                    acp_v2::CursorMessageAnchor::new(
                        "earlier",
                        acp_v2::CursorAnchorPosition::After,
                    ),
                )),
                cx,
            );
        });
        cx.run_until_parked();
        let editor = view.read_with(cx, |view, cx| {
            view.entry_view_state
                .read(cx)
                .entry(1)
                .and_then(|entry| entry.message_editor())
                .cloned()
                .expect("prompt editor")
        });
        assert!(editor.read_with(cx, |editor, cx| editor.editor().read(cx).read_only(cx)));
        let edit = |cx: &mut VisualTestContext| {
            let capabilities =
                acp_v2::CursorCapabilities::new().rewind(acp_v2::CursorRewindCapabilities::new());
            thread.update(cx, |thread, cx| {
                thread.apply_cursor_update(
                    acp_v2::CursorUpdate::new("cursor").capabilities(capabilities),
                    cx,
                )
            });
            cx.run_until_parked();
            cx.focus(&editor);
            editor.update_in(cx, |editor, window, cx| {
                assert!(!editor.editor().read(cx).read_only(cx));
                editor.set_text("Edited", window, cx);
            });
        };
        let regenerate = |cx: &mut VisualTestContext| {
            let response = connection.defer_next_rewind_response();
            view.update_in(cx, |view, window, cx| {
                view.regenerate(1, editor.clone(), window, cx)
            });
            cx.run_until_parked();
            response
        };

        edit(cx);
        regenerate(cx)
            .send(Err(anyhow::anyhow!("Agent busy")))
            .expect("pending rewind");
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.thread_error.is_some()));
        assert_eq!(editor.update(cx, |editor, cx| editor.text(cx)), "Edited");
        assert!(connection.take_receipt_prompt().is_none());

        regenerate(cx)
            .send(Err(agent_client_protocol::Error::invalid_params().into()))
            .expect("pending rewind");
        cx.run_until_parked();
        assert!(editor.read_with(cx, |editor, cx| editor.editor().read(cx).read_only(cx)));
        assert!(connection.take_receipt_prompt().is_none());
        thread.read_with(cx, |thread, _| {
            let (_, saved) = thread.recoverable_submissions().next().expect("saved edit");
            assert_eq!(
                saved.content.as_ref(),
                &[acp_v2::ContentBlock::from("Edited")]
            );
        });

        edit(cx);
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("running");
        });
        let receipt = connection.defer_next_receipt_response();
        let action_log = thread.read_with(cx, |thread, _| thread.action_log().clone());
        let buffer = cx.update(|_, cx| {
            let buffer = cx.new(|cx| Buffer::local("original", cx));
            action_log.update(cx, |log, cx| log.buffer_read(buffer.clone(), cx));
            buffer.update(cx, |buffer, cx| buffer.set_text("edited by the agent", cx));
            action_log.update(cx, |log, cx| log.buffer_edited(buffer.clone(), cx));
            buffer
        });
        cx.run_until_parked();
        assert_eq!(
            action_log.read_with(cx, |log, cx| log.changed_buffers(cx).count()),
            1
        );
        view.update_in(cx, |view, window, cx| {
            view.add_to_queue(vec!["Queued".into()], vec![], window, cx);
        });
        let confirmed = regenerate(cx);
        thread.update(cx, |thread, cx| {
            thread
                .update_session_state(
                    acp_v2::StateUpdate::Idle(
                        acp_v2::IdleStateUpdate::new().stop_reason(acp_v2::StopReason::Cancelled),
                    ),
                    cx,
                )
                .expect("cancelled");
        });
        cx.run_until_parked();
        assert!(connection.take_receipt_prompt().is_none());
        thread.update(cx, |thread, cx| {
            thread
                .apply_session_rewound("cursor".into(), cx)
                .expect("rewind update");
        });
        cx.run_until_parked();
        assert!(connection.take_receipt_prompt().is_none());
        assert_eq!(thread.read_with(cx, |thread, _| thread.entries().len()), 1);
        confirmed.send(Ok(())).expect("pending rewind");
        cx.run_until_parked();
        assert_eq!(
            connection.take_receipt_prompt(),
            Some(vec!["Edited".into()])
        );
        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.text()),
            "edited by the agent"
        );
        assert_eq!(
            action_log.read_with(cx, |log, cx| log.changed_buffers(cx).count()),
            1
        );
        view.read_with(cx, |view, _| {
            assert_eq!(view.message_queue.len(), 1);
            assert!(view.editing_message.is_none());
            assert!(view.thread_error.is_none());
        });
        receipt
            .send(Ok(acp_v2::PromptResponse::new("replacement")))
            .expect("receipt");
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_user_message_is_editable_when_thread_can_rewind(cx: &mut TestAppContext) {
        assert!(user_message_is_editable(StubAgentConnection::new(), false, cx).await);
    }

    #[gpui::test]
    async fn test_user_message_is_read_only_without_truncate(cx: &mut TestAppContext) {
        let connection = StubAgentConnection::new().with_supports_truncate(false);
        assert!(!user_message_is_editable(connection, false, cx).await);
    }

    #[gpui::test]
    async fn test_subagent_user_message_is_read_only(cx: &mut TestAppContext) {
        assert!(!user_message_is_editable(StubAgentConnection::new(), true, cx).await);
    }

    async fn user_message_is_editable(
        connection: StubAgentConnection,
        subagent: bool,
        cx: &mut TestAppContext,
    ) -> bool {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        let root =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let thread = if subagent {
            let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
            let child = conversation_view.update(cx, |view, cx| {
                create_test_acp_thread(
                    Some(root_session_id),
                    "child",
                    Rc::new(connection.clone()),
                    view.project.clone(),
                    cx,
                )
            });
            root.update(cx, |root, cx| root.register_subagent(child.clone(), cx));
            child
        } else {
            root
        };
        thread
            .update(cx, |thread, cx| {
                thread.upsert_local_user_message(
                    ClientUserMessageId::new(),
                    vec!["Hello".into()],
                    cx,
                )
            })
            .expect("user message");
        cx.run_until_parked();

        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        conversation_view.read_with(cx, |view, cx| {
            let thread_view = view.thread_view(&session_id).expect("thread view");
            let thread_view = thread_view.read(cx);
            let read_only = thread_view
                .entry_view_state
                .read(cx)
                .entry(0)
                .and_then(|entry| entry.message_editor())
                .expect("user message editor")
                .read(cx)
                .editor()
                .read(cx)
                .read_only(cx);
            let can_edit = thread_view.thread.read(cx).edit_target(0, cx).is_some();
            assert_eq!(can_edit, !read_only);
            can_edit
        })
    }

    #[gpui::test]
    async fn test_message_doesnt_send_if_empty(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("", window, cx);
        });

        let thread = cx.read(|cx| {
            conversation_view
                .read(cx)
                .active_thread()
                .unwrap()
                .read(cx)
                .thread
                .clone()
        });
        let entries_before = cx.read(|cx| thread.read(cx).entries().len());

        active_thread(&conversation_view, cx).update_in(cx, |view, window, cx| {
            view.send(window, cx);
        });
        cx.run_until_parked();

        let entries_after = cx.read(|cx| thread.read(cx).entries().len());
        assert_eq!(
            entries_before, entries_after,
            "No message should be sent when editor is empty"
        );
    }

    #[gpui::test]
    async fn test_focused_read_only_keyed_user_message_refreshes_supported_snapshot(
        cx: &mut TestAppContext,
    ) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| {
                thread.upsert_user_message(
                    acp_v2::UserMessage::new("keyed-user").content(vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new("Original text")),
                    ]),
                    cx,
                )
            })
            .expect("initial keyed user message");
        cx.run_until_parked();

        let editor = thread_view.read_with(cx, |view, cx| {
            view.entry_view_state
                .read(cx)
                .entry(0)
                .and_then(|entry| entry.message_editor())
                .cloned()
                .expect("keyed user message editor")
        });
        editor.read_with(cx, |editor, cx| {
            assert!(editor.editor().read(cx).read_only(cx));
        });
        assert_eq!(
            editor.update(cx, |editor, cx| editor.text(cx)),
            "Original text"
        );
        cx.focus(&editor);
        editor.update_in(cx, |editor, window, cx| {
            assert!(editor.focus_handle(cx).is_focused(window));
        });

        thread
            .update(cx, |thread, cx| {
                thread.upsert_user_message(
                    acp_v2::UserMessage::new("keyed-user").content(vec![
                        acp_v2::ContentBlock::Text(acp_v2::TextContent::new("Replacement text")),
                    ]),
                    cx,
                )
            })
            .expect("replace keyed user message");
        cx.run_until_parked();

        assert_eq!(thread.read_with(cx, |thread, _| thread.entries().len()), 1);
        assert_eq!(
            editor.update(cx, |editor, cx| editor.text(cx)),
            "Replacement text",
            "a focused read-only editor has no draft to preserve",
        );

        for cleared_content in [None, Some(Vec::new()), Some(vec!["".into()])] {
            thread
                .update(cx, |thread, cx| {
                    thread.upsert_user_message(
                        acp_v2::UserMessage::new("keyed-user")
                            .content(vec!["Replacement text".into()]),
                        cx,
                    )
                })
                .expect("restore source before clearing");
            cx.run_until_parked();
            thread
                .update(cx, |thread, cx| {
                    thread.upsert_user_message(
                        acp_v2::UserMessage::new("keyed-user").content(cleared_content),
                        cx,
                    )
                })
                .expect("clear keyed source");
            cx.run_until_parked();
            assert_eq!(editor.update(cx, |editor, cx| editor.text(cx)), "");
        }
    }

    #[gpui::test]
    async fn test_keyed_user_metadata_and_identical_snapshots_preserve_selection(
        cx: &mut TestAppContext,
    ) {
        use agent_client_protocol::v2::schema as acp_v2;
        use multi_buffer::MultiBufferOffset;

        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| {
                thread.upsert_user_message(
                    acp_v2::UserMessage::new("keyed-user").content(vec!["Original text".into()]),
                    cx,
                )
            })
            .expect("initial keyed user message");
        cx.run_until_parked();
        let editor = thread_view.read_with(cx, |view, cx| {
            view.entry_view_state
                .read(cx)
                .entry(0)
                .and_then(|entry| entry.message_editor())
                .cloned()
                .expect("keyed user message editor")
        });
        cx.focus(&editor);
        for update in [
            acp_v2::UserMessage::new("keyed-user"),
            acp_v2::UserMessage::new("keyed-user").meta(acp_v2::Meta::from_iter([(
                "label".into(),
                serde_json::json!("new"),
            )])),
            acp_v2::UserMessage::new("keyed-user").content(vec!["Original text".into()]),
        ] {
            editor.update_in(cx, |message_editor, window, cx| {
                message_editor.editor().update(cx, |editor, cx| {
                    assert!(editor.read_only(cx));
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([MultiBufferOffset(0)..MultiBufferOffset(4)]);
                    });
                });
            });
            thread
                .update(cx, |thread, cx| thread.upsert_user_message(update, cx))
                .expect("update unchanged user content");
            cx.run_until_parked();
            editor.update(cx, |message_editor, cx| {
                message_editor.editor().update(cx, |editor, cx| {
                    let snapshot = editor.display_snapshot(cx);
                    assert_eq!(
                        editor
                            .selections
                            .newest::<MultiBufferOffset>(&snapshot)
                            .range(),
                        MultiBufferOffset(0)..MultiBufferOffset(4),
                    );
                });
            });
        }
    }

    async fn assert_unsupported_source_message_cannot_regenerate(
        unsupported: agent_client_protocol::v2::schema::ContentBlock,
        cx: &mut TestAppContext,
    ) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| thread.send_raw("original", cx))
            .await
            .expect("send initial message");
        cx.run_until_parked();

        let client_id = ClientUserMessageId::new();
        thread.update(cx, |thread, cx| {
            thread.push_user_content_block(
                Some(client_id.clone()),
                acp_v2::ContentBlock::Text(acp_v2::TextContent::new("still visible")),
                cx,
            );
        });
        cx.run_until_parked();

        let index = thread.read_with(cx, |thread, _| thread.entries().len() - 1);
        let entry_view_state = thread_view.read_with(cx, |view, _| view.entry_view_state.clone());
        let editor = entry_view_state.read_with(cx, |state, _| {
            state
                .entry(index)
                .and_then(|entry| entry.message_editor())
                .cloned()
                .expect("user message editor")
        });
        cx.focus(&editor);
        thread_view.read_with(cx, |view, _| assert_eq!(view.editing_message, Some(index)));
        thread.update(cx, |thread, cx| {
            thread.push_user_content_block(Some(client_id), unsupported.clone(), cx);
        });
        cx.run_until_parked();

        thread_view.read_with(cx, |view, _| assert_eq!(view.editing_message, None));
        let rendered = editor.update(cx, |editor, cx| editor.text(cx));
        assert!(rendered.contains("still visible"));
        assert!(rendered.contains("Unsupported message content"));
        cx.simulate_input("attempted edit");
        assert_eq!(editor.update(cx, |editor, cx| editor.text(cx)), rendered);

        thread_view.update_in(cx, |view, window, cx| {
            view.handle_entry_view_event(
                &entry_view_state,
                &EntryViewEvent {
                    entry_index: index,
                    view_event: ViewEvent::MessageEditorEvent(
                        editor.clone(),
                        MessageEditorEvent::Send,
                    ),
                },
                window,
                cx,
            );
            view.regenerate(index, editor.clone(), window, cx);
        });
        let other_editor = entry_view_state.read_with(cx, |state, _| {
            state
                .entry(0)
                .and_then(|entry| entry.message_editor())
                .cloned()
                .expect("original editor")
        });
        cx.focus(&other_editor);
        other_editor.update_in(cx, |editor, window, cx| {
            assert!(editor.focus_handle(cx).is_focused(window));
        });
        let composer = message_editor(&conversation_view, cx);
        cx.focus(&composer);
        cx.run_until_parked();
        thread_view.read_with(cx, |view, _| assert_eq!(view.editing_message, None));
        thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread.entries()[index]
                    .user_message()
                    .expect("user message")
                    .content
                    .source_blocks()[1],
                unsupported
            );
            assert_eq!(thread.entries().len(), index + 1);
        });
    }

    #[gpui::test]
    async fn test_unsupported_source_message_cannot_regenerate(cx: &mut TestAppContext) {
        use agent_client_protocol::v2::schema as acp_v2;

        assert_unsupported_source_message_cannot_regenerate(
            acp_v2::ContentBlock::Other(acp_v2::OtherContentBlock::new(
                "_future",
                Default::default(),
            )),
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn test_unknown_annotation_source_message_cannot_regenerate(cx: &mut TestAppContext) {
        use agent_client_protocol::v2::schema as acp_v2;

        assert_unsupported_source_message_cannot_regenerate(
            acp_v2::ContentBlock::Text(acp_v2::TextContent::new("annotated text").annotations(
                acp_v2::Annotations::new().audience(vec![acp_v2::Role::Other("_future".into())]),
            )),
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn test_regenerate_does_not_resend_fallback_after_delayed_rewind(
        cx: &mut TestAppContext,
    ) {
        use agent_client_protocol::v2::schema as acp_v2;

        init_test(cx);
        for (cancel_before_update, cancel_after_update) in
            [(false, false), (true, false), (false, true)]
        {
            let connection = StubAgentConnection::new();
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
            add_to_workspace(conversation_view.clone(), cx);
            let thread_view = active_thread(&conversation_view, cx);
            let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
            let prompt = thread.update(cx, |thread, cx| thread.send_raw("original", cx));
            cx.run_until_parked();
            let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
            connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn);
            prompt.await.expect("initial prompt should finish");
            cx.run_until_parked();

            let client_id = thread.read_with(cx, |thread, _| {
                thread
                    .entries()
                    .first()
                    .and_then(|entry| entry.user_message())
                    .and_then(|message| message.client_id.clone())
                    .expect("initial user message")
            });
            let editor = thread_view.read_with(cx, |view, cx| {
                view.entry_view_state
                    .read(cx)
                    .entry(0)
                    .and_then(|entry| entry.message_editor())
                    .cloned()
                    .expect("initial message editor")
            });
            cx.focus(&editor);
            editor.update_in(cx, |editor, window, cx| {
                editor.set_text("edited", window, cx);
            });
            let finish_truncate = connection.defer_next_truncate();
            thread_view.update_in(cx, |view, window, cx| {
                view.regenerate(0, editor.clone(), window, cx);
            });
            cx.run_until_parked();
            assert_eq!(thread.read_with(cx, |thread, _| thread.entries().len()), 1);

            if cancel_before_update {
                thread_view.update_in(cx, |view, window, cx| {
                    view.cancel_editing(&Default::default(), window, cx);
                });
            }
            thread.update(cx, |thread, cx| {
                thread.push_user_content_block(
                    Some(client_id),
                    acp_v2::ContentBlock::Other(acp_v2::OtherContentBlock::new(
                        "_future",
                        Default::default(),
                    )),
                    cx,
                );
            });
            cx.run_until_parked();
            if cancel_after_update {
                thread_view.update_in(cx, |view, window, cx| {
                    view.cancel_editing(&Default::default(), window, cx);
                });
            }
            assert!(
                editor
                    .update(cx, |editor, cx| editor.text(cx))
                    .contains("Unsupported message content")
            );
            finish_truncate
                .send(())
                .expect("truncate should be pending");
            cx.run_until_parked();

            let resent =
                thread.read_with(cx, |thread, _| thread.status() == ThreadStatus::Generating);
            if resent {
                connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
                cx.run_until_parked();
            }
            assert!(!resent, "regeneration must not submit a read-only fallback");
            thread.read_with(cx, |thread, _| assert!(thread.entries().is_empty()));
            thread_view.read_with(cx, |view, _| assert!(view.thread_error.is_some()));
        }
    }

    #[gpui::test]
    async fn test_message_editing_regenerate(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Response".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Original message to edit", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        let user_message_editor = conversation_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                None
            );
            assert_eq!(
                view.active_thread()
                    .unwrap()
                    .read(cx)
                    .thread
                    .read(cx)
                    .entries()
                    .len(),
                2
            );

            view.active_thread()
                .map(|active| &active.read(cx).entry_view_state)
                .as_ref()
                .unwrap()
                .read(cx)
                .entry(0)
                .unwrap()
                .message_editor()
                .unwrap()
                .clone()
        });

        // Focus
        cx.focus(&user_message_editor);

        // Edit
        user_message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Edited message content", window, cx);
        });

        // Send
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("New Response".into()),
        )]);

        user_message_editor.update_in(cx, |_editor, window, cx| {
            window.dispatch_action(Box::new(Chat), cx);
        });

        cx.run_until_parked();

        conversation_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                None
            );

            let entries = view
                .active_thread()
                .unwrap()
                .read(cx)
                .thread
                .read(cx)
                .entries();
            assert_eq!(entries.len(), 2);
            assert_eq!(
                entries[0].to_markdown(cx),
                "## User\n\nEdited message content\n\n"
            );
            assert_eq!(
                entries[1].to_markdown(cx),
                "## Assistant\n\nNew Response\n\n"
            );

            let entry_view_state = view
                .active_thread()
                .map(|active| &active.read(cx).entry_view_state)
                .unwrap();
            let new_editor = entry_view_state.read_with(cx, |state, _cx| {
                assert!(!state.entry(1).unwrap().has_content());
                state.entry(0).unwrap().message_editor().unwrap().clone()
            });

            assert_eq!(new_editor.read(cx).text(cx), "Edited message content");
        })
    }

    #[gpui::test]
    async fn test_message_editing_while_generating(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Original message to edit", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        let (user_message_editor, session_id) = conversation_view.read_with(cx, |view, cx| {
            let thread = view.active_thread().unwrap().read(cx).thread.read(cx);
            assert_eq!(thread.entries().len(), 1);

            let editor = view
                .active_thread()
                .map(|active| &active.read(cx).entry_view_state)
                .as_ref()
                .unwrap()
                .read(cx)
                .entry(0)
                .unwrap()
                .message_editor()
                .unwrap()
                .clone();

            (editor, thread.session_id().clone())
        });

        // Focus
        cx.focus(&user_message_editor);

        conversation_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                Some(0)
            );
        });

        // Edit
        user_message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Edited message content", window, cx);
        });

        conversation_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                Some(0)
            );
        });

        // Finish streaming response
        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                    "Response".into(),
                )),
                cx,
            );
            connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
        });

        conversation_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                Some(0)
            );
        });

        cx.run_until_parked();

        // Should still be editing
        cx.update(|window, cx| {
            assert!(user_message_editor.focus_handle(cx).is_focused(window));
            assert_eq!(
                conversation_view
                    .read(cx)
                    .active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                Some(0)
            );
            assert_eq!(
                user_message_editor.read(cx).text(cx),
                "Edited message content"
            );
        });
    }

    #[gpui::test]
    async fn test_stale_stop_does_not_disable_follow_tail_during_regenerate(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let connection = StubAgentConnection::new();

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Original message to edit", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        let user_message_editor = conversation_view.read_with(cx, |view, cx| {
            view.active_thread()
                .map(|active| &active.read(cx).entry_view_state)
                .as_ref()
                .unwrap()
                .read(cx)
                .entry(0)
                .unwrap()
                .message_editor()
                .unwrap()
                .clone()
        });

        cx.focus(&user_message_editor);
        user_message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Edited message content", window, cx);
        });

        user_message_editor.update_in(cx, |_editor, window, cx| {
            window.dispatch_action(Box::new(Chat), cx);
        });

        cx.run_until_parked();

        conversation_view.read_with(cx, |view, cx| {
            let active = view.active_thread().unwrap();
            let active = active.read(cx);

            assert_eq!(active.thread.read(cx).status(), ThreadStatus::Generating);
            assert!(
                active.list_state.is_following_tail(),
                "stale stop events from the cancelled turn must not disable follow-tail for the new turn"
            );
        });
    }

    struct GeneratingThreadSetup {
        conversation_view: Entity<ConversationView>,
        thread: Entity<AcpThread>,
        message_editor: Entity<MessageEditor>,
    }

    async fn setup_generating_thread(
        cx: &mut TestAppContext,
    ) -> (GeneratingThreadSetup, &mut VisualTestContext) {
        let connection = StubAgentConnection::new();

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        let (thread, session_id) = conversation_view.read_with(cx, |view, cx| {
            let thread = view
                .active_thread()
                .as_ref()
                .unwrap()
                .read(cx)
                .thread
                .clone();
            (thread.clone(), thread.read(cx).session_id().clone())
        });

        cx.run_until_parked();

        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                    "Response chunk".into(),
                )),
                cx,
            );
        });

        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.status(), ThreadStatus::Generating);
        });

        (
            GeneratingThreadSetup {
                conversation_view,
                thread,
                message_editor,
            },
            cx,
        )
    }

    #[gpui::test]
    async fn test_escape_cancels_generation_from_conversation_focus(cx: &mut TestAppContext) {
        init_test(cx);

        let (setup, cx) = setup_generating_thread(cx).await;

        let focus_handle = setup
            .conversation_view
            .read_with(cx, |view, cx| view.focus_handle(cx));
        cx.update(|window, cx| {
            window.focus(&focus_handle, cx);
        });

        setup.conversation_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(menu::Cancel.boxed_clone(), cx);
        });

        cx.run_until_parked();

        setup.thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.status(), ThreadStatus::Idle);
        });
    }

    #[gpui::test]
    async fn test_escape_cancels_generation_from_editor_focus(cx: &mut TestAppContext) {
        init_test(cx);

        let (setup, cx) = setup_generating_thread(cx).await;

        let editor_focus_handle = setup
            .message_editor
            .read_with(cx, |editor, cx| editor.focus_handle(cx));
        cx.update(|window, cx| {
            window.focus(&editor_focus_handle, cx);
        });

        setup.message_editor.update_in(cx, |_, window, cx| {
            window.dispatch_action(editor::actions::Cancel.boxed_clone(), cx);
        });

        cx.run_until_parked();

        setup.thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.status(), ThreadStatus::Idle);
        });
    }

    #[gpui::test]
    async fn test_escape_when_idle_is_noop(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let thread = conversation_view.read_with(cx, |view, cx| {
            view.active_thread().unwrap().read(cx).thread.clone()
        });

        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.status(), ThreadStatus::Idle);
        });

        let focus_handle = conversation_view.read_with(cx, |view, _cx| view.focus_handle.clone());
        cx.update(|window, cx| {
            window.focus(&focus_handle, cx);
        });

        conversation_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(menu::Cancel.boxed_clone(), cx);
        });

        cx.run_until_parked();

        thread.read_with(cx, |thread, _cx| {
            assert_eq!(thread.status(), ThreadStatus::Idle);
        });
    }

    #[gpui::test]
    async fn test_interrupt(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Message 1", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        let (thread, session_id) = conversation_view.read_with(cx, |view, cx| {
            let thread = view.active_thread().unwrap().read(cx).thread.clone();

            (thread.clone(), thread.read(cx).session_id().clone())
        });

        cx.run_until_parked();

        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                    "Message 1 resp".into(),
                )),
                cx,
            );
        });

        cx.run_until_parked();

        thread.read_with(cx, |thread, cx| {
            assert_eq!(
                thread.to_markdown(cx),
                indoc::indoc! {"
                        ## User

                        Message 1

                        ## Assistant

                        Message 1 resp

                    "}
            )
        });

        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Message 2", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.interrupt_and_send(window, cx));

        cx.update(|_, cx| {
            // Simulate a response sent after beginning to cancel
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new("onse".into())),
                cx,
            );
        });

        cx.run_until_parked();

        // Last Message 1 response should appear before Message 2
        thread.read_with(cx, |thread, cx| {
            assert_eq!(
                thread.to_markdown(cx),
                indoc::indoc! {"
                        ## User

                        Message 1

                        ## Assistant

                        Message 1 response

                        ## User

                        Message 2

                    "}
            )
        });

        cx.update(|_, cx| {
            connection.send_update(
                session_id.clone(),
                acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                    "Message 2 response".into(),
                )),
                cx,
            );
            connection.end_turn(session_id.clone(), acp_v1::StopReason::EndTurn);
        });

        cx.run_until_parked();

        thread.read_with(cx, |thread, cx| {
            assert_eq!(
                thread.to_markdown(cx),
                indoc::indoc! {"
                        ## User

                        Message 1

                        ## Assistant

                        Message 1 response

                        ## User

                        Message 2

                        ## Assistant

                        Message 2 response

                    "}
            )
        });
    }

    #[gpui::test]
    async fn test_message_editing_insert_selections(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Response".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Original message to edit", window, cx)
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        let user_message_editor = conversation_view.read_with(cx, |conversation_view, cx| {
            conversation_view
                .active_thread()
                .map(|active| &active.read(cx).entry_view_state)
                .as_ref()
                .unwrap()
                .read(cx)
                .entry(0)
                .expect("Should have at least one entry")
                .message_editor()
                .expect("Should have message editor")
                .clone()
        });

        cx.focus(&user_message_editor);
        conversation_view.read_with(cx, |view, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                Some(0)
            );
        });

        // Ensure to edit the focused message before proceeding otherwise, since
        // its content is not different from what was sent, focus will be lost.
        user_message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Original message to edit with ", window, cx)
        });

        // Create a simple buffer with some text so we can create a selection
        // that will then be added to the message being edited.
        let (workspace, project) = conversation_view.read_with(cx, |conversation_view, _cx| {
            (
                conversation_view.workspace.clone(),
                conversation_view.project.clone(),
            )
        });
        let buffer = project.update(cx, |project, cx| {
            project.create_local_buffer("let a = 10 + 10;", None, false, cx)
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                let editor = cx.new(|cx| {
                    let mut editor =
                        Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx);

                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([MultiBufferOffset(8)..MultiBufferOffset(15)]);
                    });

                    editor
                });
                workspace.add_item_to_active_pane(Box::new(editor), None, false, window, cx);
            })
            .unwrap();

        conversation_view.update_in(cx, |view, window, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                Some(0)
            );
            let workspace = workspace.upgrade().unwrap();
            let selection = workspace
                .update(cx, |workspace, cx| {
                    AgentContextSource::from_active(workspace, cx)?
                        .read_selection(workspace, false, cx)
                })
                .unwrap();
            view.insert_selection(selection, window, cx);
        });

        user_message_editor.read_with(cx, |editor, cx| {
            let text = editor.editor().read(cx).text(cx);
            let expected_text = String::from("Original message to edit with selection ");

            assert_eq!(text, expected_text);
        });
    }

    #[gpui::test]
    async fn test_insert_selections(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Response".into()),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Can you review this snippet ", window, cx)
        });

        // Create a simple buffer with some text so we can create a selection
        // that will then be added to the message being edited.
        let (workspace, project) = conversation_view.read_with(cx, |conversation_view, _cx| {
            (
                conversation_view.workspace.clone(),
                conversation_view.project.clone(),
            )
        });
        let buffer = project.update(cx, |project, cx| {
            project.create_local_buffer("let a = 10 + 10;", None, false, cx)
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                let editor = cx.new(|cx| {
                    let mut editor =
                        Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx);

                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([MultiBufferOffset(8)..MultiBufferOffset(15)]);
                    });

                    editor
                });
                workspace.add_item_to_active_pane(Box::new(editor), None, false, window, cx);
            })
            .unwrap();

        conversation_view.update_in(cx, |view, window, cx| {
            assert_eq!(
                view.active_thread()
                    .and_then(|active| active.read(cx).editing_message),
                None
            );
            let workspace = view.workspace.upgrade().unwrap();
            let selection = workspace
                .update(cx, |workspace, cx| {
                    AgentContextSource::from_active(workspace, cx)?
                        .read_selection(workspace, false, cx)
                })
                .unwrap();
            view.insert_selection(selection, window, cx);
        });

        message_editor.read_with(cx, |editor, cx| {
            let text = editor.text(cx);
            let expected_txt = String::from("Can you review this snippet selection ");

            assert_eq!(text, expected_txt);
        })
    }

    #[gpui::test]
    async fn test_terminal_snapshots_reuse_the_read_only_tool_view(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread.update(cx, |thread, cx| {
            thread
                .upsert_wire_tool_call(
                    acp_v2::ToolCallUpdate::new("tool")
                        .title("Run command")
                        .kind(acp_v2::ToolKind::Execute)
                        .status(acp_v2::ToolCallStatus::Completed)
                        .content(vec![acp_v2::ToolCallContent::Terminal(
                            acp_v2::Terminal::new("display"),
                        )]),
                    cx,
                )
                .expect("reference before terminal state");
        });
        cx.run_until_parked();
        let entry_state = thread_view.read_with(cx, |view, _| view.entry_view_state.clone());
        entry_state.update(cx, |state, cx| {
            state.expand_tool_call(acp_v2::ToolCallId::new("tool"));
            cx.notify();
        });
        let terminal = thread.read_with(cx, |thread, _| {
            thread
                .terminal(acp_v2::TerminalId::new("display"))
                .expect("placeholder")
        });
        let renderer = terminal.read_with(cx, |terminal, _| terminal.inner().clone());
        let terminal_view = entry_state.read_with(cx, |state, _| {
            state
                .entry(0)
                .and_then(|entry| entry.terminal(&terminal))
                .expect("terminal view")
        });
        assert!(terminal_view.read_with(cx, |view, _| view.is_read_only()));

        thread.update(cx, |thread, cx| {
            thread
                .upsert_display_terminal(
                    "display".into(),
                    acp_thread::DisplayTerminalPatch {
                        capabilities: Default::default(),
                        command: agent_client_protocol::schema::MaybeUndefined::Value(
                            "actual command".into(),
                        ),
                        output: agent_client_protocol::schema::MaybeUndefined::Value(
                            acp_thread::DisplayTerminalOutput {
                                data: b"old output".to_vec(),
                                meta: None,
                            },
                        ),
                        exit_status: agent_client_protocol::schema::MaybeUndefined::Value(
                            acp_v2::TerminalExitStatus::new().exit_code(7),
                        ),
                        ..Default::default()
                    },
                    cx,
                )
                .expect("terminal snapshot");
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("terminal-tool-failed-Some(7)").is_some());
        assert!(
            renderer
                .read_with(cx, |terminal, _| terminal.get_content())
                .contains("old output")
        );

        thread.update(cx, |thread, cx| {
            thread
                .upsert_display_terminal(
                    "display".into(),
                    acp_thread::DisplayTerminalPatch {
                        capabilities: Default::default(),
                        output: agent_client_protocol::schema::MaybeUndefined::Value(
                            acp_thread::DisplayTerminalOutput {
                                data: b"new output".to_vec(),
                                meta: None,
                            },
                        ),
                        ..Default::default()
                    },
                    cx,
                )
                .expect("replace output without changing completion");
        });
        cx.run_until_parked();
        renderer.read_with(cx, |terminal, _| {
            let content = terminal.get_content();
            assert!(content.contains("new output"));
            assert!(!content.contains("old output"));
        });
        assert!(cx.debug_bounds("terminal-tool-failed-Some(7)").is_some());
        assert!(cx.debug_bounds("ICON-Stop").is_none());
        assert_eq!(
            terminal.read_with(cx, |terminal, _| terminal.inner().clone()),
            renderer
        );
        assert_eq!(
            entry_state.read_with(cx, |state, _| state
                .entry(0)
                .and_then(|entry| entry.terminal(&terminal))),
            Some(terminal_view),
        );

        thread.update(cx, |thread, cx| {
            thread
                .upsert_display_terminal(
                    "display".into(),
                    acp_thread::DisplayTerminalPatch {
                        capabilities: Default::default(),
                        output: agent_client_protocol::schema::MaybeUndefined::Null,
                        exit_status: agent_client_protocol::schema::MaybeUndefined::Null,
                        ..Default::default()
                    },
                    cx,
                )
                .expect("clear output and exit information");
        });
        cx.run_until_parked();
        assert!(
            renderer
                .read_with(cx, |terminal, _| terminal.get_content())
                .is_empty()
        );
        assert!(cx.debug_bounds("terminal-tool-failed-Some(7)").is_none());
    }

    #[gpui::test]
    async fn test_display_terminal_does_not_move_to_background_when_tool_completes(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        for (exit_status, failure_selector) in [
            (
                acp_v1::TerminalExitStatus::new().exit_code(7),
                "terminal-tool-failed-Some(7)",
            ),
            (
                acp_v1::TerminalExitStatus::new().signal("SIGTERM"),
                "terminal-tool-failed-None",
            ),
            (
                acp_v1::TerminalExitStatus::new().exit_code(u32::MAX),
                "terminal-tool-failed-Some(4294967295)",
            ),
        ] {
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
            add_to_workspace_with_size(conversation_view.clone(), true, cx);
            let thread_view = active_thread(&conversation_view, cx);
            let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
            let terminal_id = acp_v1::TerminalId::new("provider-terminal");
            let tool_id = acp_v2::ToolCallId::new("provider-tool");
            let terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    Default::default(),
                    terminal::terminal_settings::AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    util::paths::PathStyle::local(),
                )
                .subscribe(cx)
            });
            let display_terminal = terminal.clone();
            thread.update(cx, |thread, cx| {
                thread.on_terminal_provider_event(
                    acp_thread::TerminalProviderEvent::Created {
                        terminal_id: terminal_id.clone(),
                        label: "provider command".into(),
                        cwd: None,
                        output_byte_limit: None,
                        terminal,
                    },
                    cx,
                );
                thread
                    .handle_session_update(
                        acp_v1::SessionUpdate::ToolCall(
                            acp_v1::ToolCall::new(
                                acp_v1::ToolCallId::new(tool_id.0.clone()),
                                "provider command",
                            )
                            .kind(acp_v1::ToolKind::Execute)
                            .status(acp_v1::ToolCallStatus::InProgress)
                            .content(vec![
                                acp_v1::ToolCallContent::Terminal(acp_v1::Terminal::new(
                                    terminal_id.clone(),
                                )),
                            ]),
                        ),
                        cx,
                    )
                    .expect("terminal tool call");
            });
            cx.run_until_parked();
            let entry_state = thread_view.read_with(cx, |view, _| view.entry_view_state.clone());
            entry_state.update(cx, |state, cx| {
                state.expand_tool_call(tool_id.clone());
                cx.notify();
            });
            let acp_terminal = thread.read_with(cx, |thread, _| {
                thread
                    .terminal(acp_v2::TerminalId::new(terminal_id.0.clone()))
                    .expect("terminal tool call should contain a terminal")
            });
            let terminal_view = entry_state.read_with(cx, |state, _| {
                state
                    .entry(0)
                    .and_then(|entry| entry.terminal(&acp_terminal))
                    .expect("terminal tool card should contain a terminal view")
            });
            assert!(terminal_view.read_with(cx, |view, _| view.is_read_only()));

            display_terminal.update(cx, |terminal, _| {
                assert!(terminal.take_input_log().is_empty());
            });
            terminal_view.update_in(cx, |view, window, cx| {
                window.focus(&view.focus_handle(cx), cx);
            });
            cx.simulate_keystrokes("a");
            assert!(
                display_terminal
                    .update(cx, |terminal, _| terminal.take_input_log())
                    .is_empty(),
                "input dispatched to a display-only terminal view must not reach the lower terminal",
            );

            thread.update(cx, |thread, cx| {
                thread.on_terminal_provider_event(
                    acp_thread::TerminalProviderEvent::Output {
                        terminal_id: terminal_id.clone(),
                        data: b"provider output remains visible".to_vec(),
                    },
                    cx,
                );
            });
            cx.run_until_parked();
            assert!(
                display_terminal
                    .read_with(cx, |terminal, _| terminal.get_content())
                    .contains("provider output remains visible"),
                "provider output should continue to render in a read-only terminal",
            );
            assert!(cx.debug_bounds("ICON-Stop").is_none());
            thread.update(cx, |thread, cx| {
                thread
                    .handle_session_update(
                        acp_v1::SessionUpdate::ToolCallUpdate(acp_v1::ToolCallUpdate::new(
                            acp_v1::ToolCallId::new(tool_id.0.clone()),
                            acp_v1::ToolCallUpdateFields::new()
                                .status(acp_v1::ToolCallStatus::Completed),
                        )),
                        cx,
                    )
                    .expect("tool completion");
            });
            cx.run_until_parked();
            assert!(entry_state.read_with(cx, |state, _| state.is_tool_call_expanded(&tool_id)));
            assert!(cx.debug_bounds(failure_selector).is_none());
            thread.update(cx, |thread, cx| {
                thread.on_terminal_provider_event(
                    acp_thread::TerminalProviderEvent::Exit {
                        terminal_id,
                        status: exit_status,
                    },
                    cx,
                );
            });
            cx.run_until_parked();
            assert!(entry_state.read_with(cx, |state, _| state.is_tool_call_expanded(&tool_id)));
            assert!(
                cx.debug_bounds(failure_selector).is_some(),
                "expected rendered header metadata: {failure_selector}",
            );
            assert!(cx.debug_bounds("ICON-Stop").is_none());
        }
    }

    #[gpui::test]
    async fn test_acp_owned_terminal_tool_card_is_interactive(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(StubAgentConnection::new()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let terminal_id = acp_v1::TerminalId::new("acp-owned-terminal");
        let tool_id = acp_v2::ToolCallId::new("acp-owned-tool");
        let lower_terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                Default::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            )
            .subscribe(cx)
        });
        assert!(!lower_terminal.read_with(cx, |terminal, _| terminal.is_pty()));

        let acp_terminal = thread.update(cx, |thread, cx| {
            let acp_terminal = thread.register_terminal_created(
                acp_v2::TerminalId::new(terminal_id.0.clone()),
                "client-owned command".into(),
                None,
                None,
                lower_terminal.clone(),
                cx,
            );
            thread
                .handle_session_update(
                    acp_v1::SessionUpdate::ToolCall(
                        acp_v1::ToolCall::new(
                            acp_v1::ToolCallId::new(tool_id.0.clone()),
                            "client-owned command",
                        )
                        .kind(acp_v1::ToolKind::Execute)
                        .status(acp_v1::ToolCallStatus::InProgress)
                        .content(vec![acp_v1::ToolCallContent::Terminal(
                            acp_v1::Terminal::new(terminal_id),
                        )]),
                    ),
                    cx,
                )
                .expect("terminal tool call");
            acp_terminal
        });
        assert!(
            acp_terminal.read_with(cx, |terminal, _| terminal.is_process_backed()),
            "registration ownership, not the lower renderer's PTY, marks this terminal process-backed",
        );

        cx.run_until_parked();
        let entry_state = thread_view.read_with(cx, |view, _| view.entry_view_state.clone());
        entry_state.update(cx, |state, cx| {
            state.expand_tool_call(tool_id);
            cx.notify();
        });
        let terminal_view = entry_state.read_with(cx, |state, _| {
            state
                .entry(0)
                .and_then(|entry| entry.terminal(&acp_terminal))
                .expect("terminal tool card should contain a terminal view")
        });
        assert!(!terminal_view.read_with(cx, |view, _| view.is_read_only()));

        lower_terminal.update(cx, |terminal, _| {
            assert!(terminal.take_input_log().is_empty());
        });
        terminal_view.update_in(cx, |view, window, cx| {
            window.focus(&view.focus_handle(cx), cx);
        });
        cx.simulate_keystrokes("a");
        assert_eq!(
            lower_terminal.update(cx, |terminal, _| terminal.take_input_log()),
            vec![b"a".to_vec()],
        );
    }

    #[gpui::test]
    async fn test_terminal_permission_buttons_remain_visible_with_long_output(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        assert_floating_terminal_permission_buttons_visible(
            "printf output",
            &"output line\n".repeat(200),
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn test_terminal_permission_buttons_remain_visible_with_long_command(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        // A command long enough that, rendered in full, it is far taller than
        // the window (e.g. an agent writing a file with a shell heredoc).
        let long_command = format!(
            "cat > generated.rs <<'EOF'\n{}EOF",
            "fn generated_line() {}\n".repeat(300)
        );
        assert_floating_terminal_permission_buttons_visible(&long_command, "", cx).await;
    }

    async fn assert_floating_terminal_permission_buttons_visible(
        command: &str,
        output: &str,
        cx: &mut TestAppContext,
    ) {
        let terminal_id = acp_v1::TerminalId::new("floating-terminal");
        let tool_call_id = acp_v2::ToolCallId::new("floating-terminal");
        let permission_options =
            ToolPermissionContext::new(TerminalTool::NAME, vec![command.to_string()])
                .build_permission_options();
        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options,
            )]));
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(
            acp_v1::ToolCall::new(acp_v1::ToolCallId::new(tool_call_id.0.clone()), command)
                .kind(acp_v1::ToolKind::Execute)
                .status(acp_v1::ToolCallStatus::Pending)
                .content(vec![acp_v1::ToolCallContent::Terminal(
                    acp_v1::Terminal::new(terminal_id.clone()),
                )]),
        )]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        cx.simulate_resize(size(px(480.), px(320.)));
        add_to_workspace_with_size(conversation_view.clone(), true, cx);

        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let lower_terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                Default::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                util::paths::PathStyle::local(),
            )
            .subscribe(cx)
        });
        thread.update(cx, |thread, cx| {
            thread.register_terminal_created(
                acp_v2::TerminalId::new(terminal_id.0.clone()),
                command.to_string(),
                None,
                None,
                lower_terminal.clone(),
                cx,
            );
        });
        lower_terminal.update(cx, |terminal, cx| {
            terminal.write_output(output.as_bytes(), cx);
        });

        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_text(&"Earlier context\n".repeat(100), window, cx);
        });
        thread_view.update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        let entry_view_state = thread_view.read_with(cx, |view, _| view.entry_view_state.clone());
        entry_view_state.update(cx, |state, cx| {
            state.expand_tool_call(tool_call_id);
            cx.notify();
        });
        // Scroll the inline tool call out of view so the floating
        // awaiting-confirmation row renders it instead.
        thread_view.update(cx, |view, cx| {
            view.list_state.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        cx.run_until_parked();

        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let permission_buttons_selector = format!("PERMISSION_BUTTONS-{session_id}-Only this time");
        let permission_buttons = cx
            .debug_bounds(Box::leak(permission_buttons_selector.into_boxed_str()))
            .expect("terminal permission buttons should be rendered");
        let floating_body = cx
            .debug_bounds("floating-terminal-tool-call-body")
            .expect("the command and its output should render in a bounded floating body");
        let viewport = cx.update(|window, _| window.viewport_size());

        assert!(
            floating_body.bottom() <= permission_buttons.top(),
            "the scrollable body must end before the permission buttons, got {floating_body:?} and {permission_buttons:?}",
        );
        assert!(
            permission_buttons.top() >= px(0.) && permission_buttons.bottom() <= viewport.height,
            "terminal permission buttons should remain inside the viewport, got {permission_buttons:?} in {viewport:?}",
        );
    }

    #[gpui::test]
    async fn test_tool_permission_buttons_terminal_with_pattern(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("terminal-1");
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id.0.clone()),
            "Run `cargo build --release`",
        )
        .kind(acp_v1::ToolKind::Edit);

        let permission_options = ToolPermissionContext::new(
            TerminalTool::NAME,
            vec!["cargo build --release".to_string()],
        )
        .build_permission_options();

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options,
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Run cargo build", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Verify the tool call is in WaitingForConfirmation state with the expected options
        conversation_view.read_with(cx, |conversation_view, cx| {
            let thread = conversation_view
                .active_thread()
                .expect("Thread should exist")
                .read(cx)
                .thread
                .clone();
            let thread = thread.read(cx);

            let tool_call = thread.entries().iter().find_map(|entry| {
                if let acp_thread::AgentThreadEntry::ToolCall(call) = entry {
                    Some(call)
                } else {
                    None
                }
            });

            assert!(tool_call.is_some(), "Expected a tool call entry");
            let tool_call = tool_call.unwrap();

            // Verify it's waiting for confirmation
            assert!(
                matches!(
                    tool_call.status(),
                    acp_thread::ToolCallStatus::WaitingForConfirmation
                ),
                "Expected WaitingForConfirmation status, got {:?}",
                tool_call.status()
            );

            // Verify the options count (granularity options only, no separate Deny option)
            if let Some(authorization) = tool_call
                .authorization_id()
                .and_then(|id| thread.permission_request(id))
            {
                let options = authorization.legacy_options().expect("legacy options");
                let PermissionOptions::Dropdown(choices) = options else {
                    panic!("Expected dropdown permission options");
                };

                assert_eq!(
                    choices.len(),
                    3,
                    "Expected 3 permission options (granularity only)"
                );

                // Verify specific button labels (now using neutral names)
                let labels: Vec<&str> = choices
                    .iter()
                    .map(|choice| choice.allow.name.as_ref())
                    .collect();
                assert!(
                    labels.contains(&"Always for terminal"),
                    "Missing 'Always for terminal' option"
                );
                assert!(
                    labels.contains(&"Always for `cargo build` commands"),
                    "Missing pattern option"
                );
                assert!(
                    labels.contains(&"Only this time"),
                    "Missing 'Only this time' option"
                );
            }
        });
    }

    #[gpui::test]
    async fn test_tool_permission_buttons_edit_file_with_path_pattern(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("edit-file-1");
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id.0.clone()),
            "Edit `src/main.rs`",
        )
        .kind(acp_v1::ToolKind::Edit);

        let permission_options =
            ToolPermissionContext::new(EditFileTool::NAME, vec!["src/main.rs".to_string()])
                .build_permission_options();

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options,
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;

        // Disable notifications
        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Edit the main file", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Verify the options
        conversation_view.read_with(cx, |conversation_view, cx| {
            let thread = conversation_view
                .active_thread()
                .expect("Thread should exist")
                .read(cx)
                .thread
                .clone();
            let thread = thread.read(cx);

            let tool_call = thread.entries().iter().find_map(|entry| {
                if let acp_thread::AgentThreadEntry::ToolCall(call) = entry {
                    Some(call)
                } else {
                    None
                }
            });

            assert!(tool_call.is_some(), "Expected a tool call entry");
            let tool_call = tool_call.unwrap();

            if let Some(authorization) = tool_call
                .authorization_id()
                .and_then(|id| thread.permission_request(id))
            {
                let options = authorization.legacy_options().expect("legacy options");
                let PermissionOptions::Dropdown(choices) = options else {
                    panic!("Expected dropdown permission options");
                };

                let labels: Vec<&str> = choices
                    .iter()
                    .map(|choice| choice.allow.name.as_ref())
                    .collect();
                assert!(
                    labels.contains(&"Always for edit file"),
                    "Missing 'Always for edit file' option"
                );
                assert!(
                    labels.contains(&"Always for `src/`"),
                    "Missing path pattern option"
                );
            } else {
                panic!("Expected WaitingForConfirmation status");
            }
        });
    }

    #[gpui::test]
    async fn test_tool_permission_buttons_fetch_with_domain_pattern(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("fetch-1");
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id.0.clone()),
            "Fetch `https://docs.rs/gpui`",
        )
        .kind(acp_v1::ToolKind::Fetch);

        let permission_options =
            ToolPermissionContext::new(FetchTool::NAME, vec!["https://docs.rs/gpui".to_string()])
                .build_permission_options();

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options,
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;

        // Disable notifications
        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Fetch the docs", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Verify the options
        conversation_view.read_with(cx, |conversation_view, cx| {
            let thread = conversation_view
                .active_thread()
                .expect("Thread should exist")
                .read(cx)
                .thread
                .clone();
            let thread = thread.read(cx);

            let tool_call = thread.entries().iter().find_map(|entry| {
                if let acp_thread::AgentThreadEntry::ToolCall(call) = entry {
                    Some(call)
                } else {
                    None
                }
            });

            assert!(tool_call.is_some(), "Expected a tool call entry");
            let tool_call = tool_call.unwrap();

            if let Some(authorization) = tool_call
                .authorization_id()
                .and_then(|id| thread.permission_request(id))
            {
                let options = authorization.legacy_options().expect("legacy options");
                let PermissionOptions::Dropdown(choices) = options else {
                    panic!("Expected dropdown permission options");
                };

                let labels: Vec<&str> = choices
                    .iter()
                    .map(|choice| choice.allow.name.as_ref())
                    .collect();
                assert!(
                    labels.contains(&"Always for fetch"),
                    "Missing 'Always for fetch' option"
                );
                assert!(
                    labels.contains(&"Always for `docs.rs`"),
                    "Missing domain pattern option"
                );
            } else {
                panic!("Expected WaitingForConfirmation status");
            }
        });
    }

    #[gpui::test]
    async fn test_tool_permission_buttons_without_pattern(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("terminal-no-pattern-1");
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id.0.clone()),
            "Run `./deploy.sh --production`",
        )
        .kind(acp_v1::ToolKind::Edit);

        // No pattern button since ./deploy.sh doesn't match the alphanumeric pattern
        let permission_options = ToolPermissionContext::new(
            TerminalTool::NAME,
            vec!["./deploy.sh --production".to_string()],
        )
        .build_permission_options();

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options,
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;

        // Disable notifications
        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Run the deploy script", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Verify only 2 options (no pattern button when command doesn't match pattern)
        conversation_view.read_with(cx, |conversation_view, cx| {
            let thread = conversation_view
                .active_thread()
                .expect("Thread should exist")
                .read(cx)
                .thread
                .clone();
            let thread = thread.read(cx);

            let tool_call = thread.entries().iter().find_map(|entry| {
                if let acp_thread::AgentThreadEntry::ToolCall(call) = entry {
                    Some(call)
                } else {
                    None
                }
            });

            assert!(tool_call.is_some(), "Expected a tool call entry");
            let tool_call = tool_call.unwrap();

            if let Some(authorization) = tool_call
                .authorization_id()
                .and_then(|id| thread.permission_request(id))
            {
                let options = authorization.legacy_options().expect("legacy options");
                let PermissionOptions::Dropdown(choices) = options else {
                    panic!("Expected dropdown permission options");
                };

                assert_eq!(
                    choices.len(),
                    2,
                    "Expected 2 permission options (no pattern option)"
                );

                let labels: Vec<&str> = choices
                    .iter()
                    .map(|choice| choice.allow.name.as_ref())
                    .collect();
                assert!(
                    labels.contains(&"Always for terminal"),
                    "Missing 'Always for terminal' option"
                );
                assert!(
                    labels.contains(&"Only this time"),
                    "Missing 'Only this time' option"
                );
                // Should NOT contain a pattern option
                assert!(
                    !labels.iter().any(|l| l.contains("commands")),
                    "Should not have pattern option"
                );
            } else {
                panic!("Expected WaitingForConfirmation status");
            }
        });
    }

    #[gpui::test]
    async fn test_authorize_tool_call_action_triggers_authorization(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("action-test-1");
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id.0.clone()),
            "Run `cargo test`",
        )
        .kind(acp_v1::ToolKind::Edit);

        let permission_options =
            ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo test".to_string()])
                .build_permission_options();

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options,
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Run tests", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Verify tool call is waiting for confirmation
        conversation_view.read_with(cx, |conversation_view, cx| {
            let tool_call = conversation_view.pending_tool_call(cx);
            assert!(
                tool_call.is_some(),
                "Expected a tool call waiting for confirmation"
            );
        });

        // Dispatch the AuthorizeToolCall action (simulating dropdown menu selection)
        conversation_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(
                crate::AuthorizeToolCall {
                    tool_call_id: "action-test-1".to_string(),
                    request_id: None,
                    session_id: None,
                    option_id: "allow".to_string(),
                    option_kind: "AllowOnce".to_string(),
                }
                .boxed_clone(),
                cx,
            );
        });

        cx.run_until_parked();

        // Verify tool call is no longer waiting for confirmation (was authorized)
        conversation_view.read_with(cx, |conversation_view, cx| {
            let tool_call = conversation_view.pending_tool_call(cx);
            assert!(
                tool_call.is_none(),
                "Tool call should no longer be waiting for confirmation after AuthorizeToolCall action"
            );
        });
    }

    #[gpui::test]
    async fn test_authorize_tool_call_action_with_pattern_option(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("pattern-action-test-1");
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id.0.clone()),
            "Run `npm install`",
        )
        .kind(acp_v1::ToolKind::Edit);

        let permission_options =
            ToolPermissionContext::new(TerminalTool::NAME, vec!["npm install".to_string()])
                .build_permission_options();

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options.clone(),
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Install dependencies", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Find the pattern option ID (the choice with non-empty sub_patterns)
        let pattern_option = match &permission_options {
            PermissionOptions::Dropdown(choices) => choices
                .iter()
                .find(|choice| !choice.sub_patterns.is_empty())
                .map(|choice| &choice.allow)
                .expect("Should have a pattern option for npm command"),
            _ => panic!("Expected dropdown permission options"),
        };

        // Dispatch action with the pattern option (simulating "Always allow `npm` commands")
        conversation_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(
                crate::AuthorizeToolCall {
                    tool_call_id: "pattern-action-test-1".to_string(),
                    request_id: None,
                    session_id: None,
                    option_id: pattern_option.option_id.0.to_string(),
                    option_kind: "AllowAlways".to_string(),
                }
                .boxed_clone(),
                cx,
            );
        });

        cx.run_until_parked();

        // Verify tool call was authorized
        conversation_view.read_with(cx, |conversation_view, cx| {
            let tool_call = conversation_view.pending_tool_call(cx);
            assert!(
                tool_call.is_none(),
                "Tool call should be authorized after selecting pattern option"
            );
        });
    }

    #[gpui::test]
    async fn test_granularity_selection_updates_state(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("granularity-test-1");
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id.0.clone()),
            "Run `cargo build`",
        )
        .kind(acp_v1::ToolKind::Edit);

        let permission_options =
            ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo build".to_string()])
                .build_permission_options();

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options.clone(),
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (thread_view, cx) = setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(thread_view.clone(), cx);

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&thread_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Build the project", window, cx);
        });

        active_thread(&thread_view, cx).update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Verify default granularity is the last option (index 2 = "Only this time")
        thread_view.read_with(cx, |thread_view, cx| {
            let state = thread_view.active_thread().unwrap();
            let state = state.read(cx);
            let request_id = state
                .thread
                .read(cx)
                .permission_request_for_tool(&tool_call_id)
                .expect("permission request exists")
                .id;
            let selected = state
                .conversation
                .read(cx)
                .permission_selections
                .get(&request_id);
            assert!(
                selected.is_none(),
                "Should have no selection initially (defaults to last)"
            );
        });

        // Select the first option (index 0 = "Always for terminal")
        thread_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(
                crate::SelectPermissionGranularity {
                    tool_call_id: "granularity-test-1".to_string(),
                    request_id: None,
                    session_id: None,
                    index: 0,
                }
                .boxed_clone(),
                cx,
            );
        });

        cx.run_until_parked();

        // Verify the selection was updated
        thread_view.read_with(cx, |thread_view, cx| {
            let state = thread_view.active_thread().unwrap();
            let state = state.read(cx);
            let request_id = state
                .thread
                .read(cx)
                .permission_request_for_tool(&tool_call_id)
                .expect("permission request exists")
                .id;
            let selected = state
                .conversation
                .read(cx)
                .permission_selections
                .get(&request_id);
            assert_eq!(
                selected.and_then(|s| s.choice_index()),
                Some(0),
                "Should have selected index 0"
            );
        });
    }

    #[gpui::test]
    async fn test_toggle_command_pattern_toggles_only_clicked_pattern(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        let (thread, conversation) = active_thread(&conversation_view, cx)
            .read_with(cx, |view, _| {
                (view.thread.clone(), view.conversation.clone())
            });
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        // A chained command gets one pattern row per sub-command (`ls`, `git status`, `git log`).
        let options = ToolPermissionContext::new(
            TerminalTool::NAME,
            vec!["ls && git status && git log".into()],
        )
        .build_permission_options();
        let (request_id, _response) =
            request_test_tool_authorization_with_options(&thread, "pipeline", options, cx);

        let toggle = |pattern_index, cx: &mut VisualTestContext| {
            conversation.update(cx, |conversation, cx| {
                conversation.toggle_permission_pattern(&session_id, request_id, pattern_index, cx);
                match conversation.permission_selections.get(&request_id) {
                    Some(thread_view::PermissionSelection::SelectedPatterns(checked)) => {
                        let mut checked = checked.clone();
                        checked.sort();
                        Some(checked)
                    }
                    Some(thread_view::PermissionSelection::Choice(_)) => {
                        panic!("toggling a pattern must not select a dropdown choice")
                    }
                    None => None,
                }
            })
        };
        // An index with no matching row must not enter pattern mode.
        assert_eq!(toggle(99, cx), None);
        // The first click on a row other than the first checks only that row.
        assert_eq!(toggle(1, cx), Some(vec![1]));
        // Later clicks add only their own row...
        assert_eq!(toggle(0, cx), Some(vec![0, 1]));
        // ...and remove only their own row.
        assert_eq!(toggle(1, cx), Some(vec![0]));
        // Unchecking the last row goes back to the default selection.
        assert_eq!(toggle(0, cx), None);
    }

    #[gpui::test]
    async fn test_allow_button_uses_selected_granularity(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("allow-granularity-test-1");
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id.0.clone()),
            "Run `npm install`",
        )
        .kind(acp_v1::ToolKind::Edit);

        let permission_options =
            ToolPermissionContext::new(TerminalTool::NAME, vec!["npm install".to_string()])
                .build_permission_options();

        // Verify we have the expected options
        let PermissionOptions::Dropdown(choices) = &permission_options else {
            panic!("Expected dropdown permission options");
        };

        assert_eq!(choices.len(), 3);
        assert!(
            choices[0]
                .allow
                .option_id
                .0
                .contains("always_allow:terminal")
        );
        assert!(
            choices[1]
                .allow
                .option_id
                .0
                .contains("always_allow:terminal")
        );
        assert!(!choices[1].sub_patterns.is_empty());
        assert_eq!(choices[2].allow.option_id.0.as_ref(), "allow");

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options.clone(),
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (thread_view, cx) = setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(thread_view.clone(), cx);

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&thread_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Install dependencies", window, cx);
        });

        active_thread(&thread_view, cx).update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Select the pattern option (index 1 = "Always for `npm` commands")
        thread_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(
                crate::SelectPermissionGranularity {
                    tool_call_id: "allow-granularity-test-1".to_string(),
                    request_id: None,
                    session_id: None,
                    index: 1,
                }
                .boxed_clone(),
                cx,
            );
        });

        cx.run_until_parked();

        // Simulate clicking the Allow button by dispatching AllowOnce action
        // which should use the selected granularity
        active_thread(&thread_view, cx).update_in(cx, |view, window, cx| {
            view.allow_once(&AllowOnce, window, cx)
        });

        cx.run_until_parked();

        // Verify tool call was authorized
        thread_view.read_with(cx, |thread_view, cx| {
            let tool_call = thread_view.pending_tool_call(cx);
            assert!(
                tool_call.is_none(),
                "Tool call should be authorized after Allow with pattern granularity"
            );
        });
    }

    #[gpui::test]
    async fn test_deny_button_uses_selected_granularity(cx: &mut TestAppContext) {
        init_test(cx);

        let tool_call_id = acp_v2::ToolCallId::new("deny-granularity-test-1");
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id.0.clone()),
            "Run `git push`",
        )
        .kind(acp_v1::ToolKind::Edit);

        let permission_options =
            ToolPermissionContext::new(TerminalTool::NAME, vec!["git push".to_string()])
                .build_permission_options();

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id.clone(),
                permission_options.clone(),
            )]));

        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Push changes", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        // Use default granularity (last option = "Only this time")
        // Simulate clicking the Deny button
        active_thread(&conversation_view, cx).update_in(cx, |view, window, cx| {
            view.reject_once(&RejectOnce, window, cx)
        });

        cx.run_until_parked();

        // Verify tool call was rejected (no longer waiting for confirmation)
        conversation_view.read_with(cx, |conversation_view, cx| {
            let tool_call = conversation_view.pending_tool_call(cx);
            assert!(
                tool_call.is_none(),
                "Tool call should be rejected after Deny"
            );
        });
    }

    #[gpui::test]
    async fn test_option_id_transformation_for_allow() {
        let permission_options = ToolPermissionContext::new(
            TerminalTool::NAME,
            vec!["cargo build --release".to_string()],
        )
        .build_permission_options();

        let PermissionOptions::Dropdown(choices) = permission_options else {
            panic!("Expected dropdown permission options");
        };

        let allow_ids: Vec<String> = choices
            .iter()
            .map(|choice| choice.allow.option_id.0.to_string())
            .collect();

        assert!(allow_ids.contains(&"allow".to_string()));
        assert_eq!(
            allow_ids
                .iter()
                .filter(|id| *id == "always_allow:terminal")
                .count(),
            2,
            "Expected two always_allow:terminal IDs (one whole-tool, one pattern with sub_patterns)"
        );
    }

    #[gpui::test]
    async fn test_option_id_transformation_for_deny() {
        let permission_options = ToolPermissionContext::new(
            TerminalTool::NAME,
            vec!["cargo build --release".to_string()],
        )
        .build_permission_options();

        let PermissionOptions::Dropdown(choices) = permission_options else {
            panic!("Expected dropdown permission options");
        };

        let deny_ids: Vec<String> = choices
            .iter()
            .map(|choice| choice.deny.option_id.0.to_string())
            .collect();

        assert!(deny_ids.contains(&"deny".to_string()));
        assert_eq!(
            deny_ids
                .iter()
                .filter(|id| *id == "always_deny:terminal")
                .count(),
            2,
            "Expected two always_deny:terminal IDs (one whole-tool, one pattern with sub_patterns)"
        );
    }

    fn flat_allow_deny_options() -> PermissionOptions {
        PermissionOptions::Flat(vec![
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new("allow"),
                "Yes",
                acp_v2::PermissionOptionKind::AllowOnce,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new("deny"),
                "No",
                acp_v2::PermissionOptionKind::RejectOnce,
            ),
        ])
    }

    fn sandbox_permission_options() -> PermissionOptions {
        PermissionOptions::Flat(vec![
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new("allow"),
                "Allow once",
                acp_v2::PermissionOptionKind::AllowOnce,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new("allow_thread"),
                "Allow for this thread",
                acp_v2::PermissionOptionKind::AllowAlways,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new("allow_always"),
                "Allow always",
                acp_v2::PermissionOptionKind::AllowAlways,
            ),
            acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new("deny"),
                "Deny",
                acp_v2::PermissionOptionKind::RejectOnce,
            ),
        ])
    }

    #[test]
    fn permission_option_for_action_prefers_explicit_sandbox_allow_always() {
        let options = sandbox_permission_options();

        let option = super::permission_option_for_action(
            &options,
            acp_v2::PermissionOptionKind::AllowAlways,
        )
        .unwrap();

        assert_eq!(option.option_id.0.as_ref(), "allow_always");
    }

    #[test]
    fn permission_option_for_action_preserves_other_kind() {
        let kind = acp_v2::PermissionOptionKind::Other("custom_permission".into());
        let options = PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
            "custom",
            "Custom permission",
            kind.clone(),
        )]);

        let option = super::permission_option_for_action(&options, kind.clone())
            .expect("custom permission kind should match");
        let outcome = SelectedPermissionOutcome::new(option.option_id.clone(), option.kind.clone());

        assert_eq!(outcome.option_id, acp_v2::PermissionOptionId::new("custom"));
        assert_eq!(outcome.option_kind, kind);
        assert!(super::resolve_outcome_from_selection(&options, None, true).is_none());
    }

    #[test]
    fn resolve_outcome_from_selection_flat_allow_picks_allow_once() {
        let options = flat_allow_deny_options();

        let outcome = super::resolve_outcome_from_selection(&options, None, true).unwrap();

        assert_eq!(outcome.option_id.0.as_ref(), "allow");
        assert_eq!(outcome.option_kind, acp_v2::PermissionOptionKind::AllowOnce);
    }

    #[test]
    fn resolve_outcome_from_selection_flat_deny_picks_reject_once() {
        let options = flat_allow_deny_options();

        let outcome = super::resolve_outcome_from_selection(&options, None, false).unwrap();

        assert_eq!(outcome.option_id.0.as_ref(), "deny");
        assert_eq!(
            outcome.option_kind,
            acp_v2::PermissionOptionKind::RejectOnce
        );
    }

    #[test]
    fn resolve_outcome_from_selection_flat_ignores_selection() {
        let options = flat_allow_deny_options();
        // Flat options never consult the granularity choice, even if one is set.
        let selection = thread_view::PermissionSelection::Choice(42);

        let outcome =
            super::resolve_outcome_from_selection(&options, Some(&selection), true).unwrap();

        assert_eq!(outcome.option_id.0.as_ref(), "allow");
    }

    #[test]
    fn resolve_outcome_from_selection_dropdown_defaults_to_last_choice_when_no_selection() {
        let options =
            ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo build".to_string()])
                .build_permission_options();

        let outcome = super::resolve_outcome_from_selection(&options, None, true).unwrap();

        // Last choice is "Only this time" → option_id "allow".
        assert_eq!(outcome.option_id.0.as_ref(), "allow");
        assert_eq!(outcome.option_kind, acp_v2::PermissionOptionKind::AllowOnce);
    }

    #[test]
    fn resolve_outcome_from_selection_dropdown_uses_selected_choice() {
        let options =
            ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo build".to_string()])
                .build_permission_options();
        let selection = thread_view::PermissionSelection::Choice(0);

        let outcome =
            super::resolve_outcome_from_selection(&options, Some(&selection), true).unwrap();

        // Choice 0 = "Always for terminal".
        assert!(outcome.option_id.0.contains("always_allow:terminal"));
        assert_eq!(
            outcome.option_kind,
            acp_v2::PermissionOptionKind::AllowAlways
        );
    }

    #[test]
    fn resolve_outcome_from_selection_dropdown_out_of_range_falls_back_to_last() {
        let options =
            ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo build".to_string()])
                .build_permission_options();
        let selection = thread_view::PermissionSelection::Choice(999);

        let outcome =
            super::resolve_outcome_from_selection(&options, Some(&selection), true).unwrap();

        // choices.get(999) is None, falls back to choices.last() → "Only this time".
        assert_eq!(outcome.option_id.0.as_ref(), "allow");
    }

    #[test]
    fn resolve_outcome_from_selection_pattern_mode_with_empty_checked_falls_back_to_last_choice() {
        // Pipeline commands produce `DropdownWithPatterns`, which is required for
        // `SelectedPatterns` to be meaningful.
        let options = ToolPermissionContext::new(
            TerminalTool::NAME,
            vec!["cargo test 2>&1 | tail".to_string()],
        )
        .build_permission_options();
        assert!(matches!(
            options,
            PermissionOptions::DropdownWithPatterns { .. }
        ));
        // Pattern mode with zero checked patterns: `build_outcome_for_checked_patterns`
        // returns None, so we fall through to `choice_index()` (which is None for
        // `SelectedPatterns`) and default to `choices.last()`.
        let selection = thread_view::PermissionSelection::SelectedPatterns(vec![]);

        let outcome =
            super::resolve_outcome_from_selection(&options, Some(&selection), true).unwrap();

        assert_eq!(outcome.option_id.0.as_ref(), "allow");
        assert_eq!(outcome.option_kind, acp_v2::PermissionOptionKind::AllowOnce);
    }

    #[test]
    fn resolve_outcome_from_selection_pattern_mode_with_checked_uses_always_with_params() {
        let options = ToolPermissionContext::new(
            TerminalTool::NAME,
            vec!["cargo test 2>&1 | tail".to_string()],
        )
        .build_permission_options();
        assert!(matches!(
            options,
            PermissionOptions::DropdownWithPatterns { .. }
        ));
        let selection = thread_view::PermissionSelection::SelectedPatterns(vec![0]);

        let outcome =
            super::resolve_outcome_from_selection(&options, Some(&selection), true).unwrap();

        assert_eq!(
            outcome.option_kind,
            acp_v2::PermissionOptionKind::AllowAlways
        );
        assert!(
            outcome.params.is_some(),
            "checked patterns should attach terminal params"
        );
    }

    #[gpui::test]
    async fn test_manually_editing_title_updates_acp_thread_title(cx: &mut TestAppContext) {
        use agent_client_protocol::schema::MaybeUndefined;

        init_test(cx);

        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let active = active_thread(&conversation_view, cx);
        let title_editor = cx.read(|cx| active.read(cx).title_editor.clone());
        let thread = cx.read(|cx| active.read(cx).thread.clone());
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());

        let thread_id = conversation_view.read_with(cx, |view, _cx| view.thread_id);
        let assert_title =
            |title: Option<&str>, title_override: Option<&str>, cx: &VisualTestContext| {
                let display_title = title_override.or(title).unwrap_or(DEFAULT_THREAD_TITLE);
                title_editor.read_with(cx, |editor, cx| {
                    assert_eq!(editor.text(cx), display_title);
                });
                thread.read_with(cx, |thread, _cx| {
                    assert_eq!(thread.title().as_deref(), title);
                });
                cx.read(|cx| {
                    let store = ThreadMetadataStore::global(cx);
                    let metadata = store
                        .read(cx)
                        .entry(thread_id)
                        .expect("RootThreadUpdated should save the thread metadata");
                    assert_eq!(metadata.title.as_deref(), title);
                    assert_eq!(metadata.title_override.as_deref(), title_override);
                    assert_eq!(metadata.display_title().as_ref(), display_title);
                    let session_info = acp_thread::AgentSessionInfo::from(metadata);
                    assert_eq!(session_info.title.as_deref(), title_override.or(title));
                });
            };

        cx.focus(&title_editor);
        for title in [Some("Agent Title"), Some("Replacement Title"), None] {
            thread.update(cx, |thread, cx| {
                let title = title
                    .map(|title| MaybeUndefined::Value(title.into()))
                    .unwrap_or(MaybeUndefined::Null);
                thread.update_session_info(acp_v2::SessionInfoUpdate::new().title(title), cx);
            });
            cx.run_until_parked();
            assert_title(title, None, cx);
            assert!(connection.take_set_title_calls().is_empty());
        }

        cx.dispatch_action(editor::actions::DeleteLine);
        cx.run_until_parked();
        cx.write_to_clipboard(ClipboardItem::new_string(DEFAULT_THREAD_TITLE.into()));
        cx.dispatch_action(Paste);
        cx.run_until_parked();
        assert_title(None, Some(DEFAULT_THREAD_TITLE), cx);
        assert!(connection.take_set_title_calls().is_empty());
        cx.focus(&conversation_view);
        cx.run_until_parked();
        assert_title(Some(DEFAULT_THREAD_TITLE), None, cx);
        assert_eq!(
            connection.take_set_title_calls(),
            vec![(session_id.clone(), DEFAULT_THREAD_TITLE.into())]
        );
        for title in [Some("Agent replacement after chosen default"), None] {
            thread.update(cx, |thread, cx| {
                let title = title
                    .map(|title| MaybeUndefined::Value(title.into()))
                    .unwrap_or(MaybeUndefined::Null);
                thread.update_session_info(acp_v2::SessionInfoUpdate::new().title(title), cx);
            });
            cx.run_until_parked();
            assert_title(title, None, cx);
            assert!(connection.take_set_title_calls().is_empty());
        }

        thread.update(cx, |thread, cx| {
            thread.update_session_info(
                acp_v2::SessionInfoUpdate::new().title("Agent title to keep"),
                cx,
            );
        });
        cx.run_until_parked();
        assert_title(Some("Agent title to keep"), None, cx);
        assert!(connection.take_set_title_calls().is_empty());
        cx.focus(&title_editor);
        cx.dispatch_action(editor::actions::DeleteLine);
        cx.run_until_parked();
        cx.write_to_clipboard(ClipboardItem::new_string("Agent title to keep".into()));
        cx.dispatch_action(Paste);
        cx.run_until_parked();
        assert_title(Some("Agent title to keep"), Some("Agent title to keep"), cx);
        assert!(connection.take_set_title_calls().is_empty());
        cx.focus(&conversation_view);
        cx.run_until_parked();
        assert_eq!(
            connection.take_set_title_calls(),
            vec![(session_id.clone(), "Agent title to keep".into())]
        );
        for title in [Some("Agent replacement after explicit choice"), None] {
            thread.update(cx, |thread, cx| {
                let title = title
                    .map(|title| MaybeUndefined::Value(title.into()))
                    .unwrap_or(MaybeUndefined::Null);
                thread.update_session_info(acp_v2::SessionInfoUpdate::new().title(title), cx);
            });
            cx.run_until_parked();
            assert_title(title, None, cx);
            assert!(connection.take_set_title_calls().is_empty());
        }

        title_editor.read_with(cx, |editor, cx| {
            assert!(!editor.read_only(cx));
        });

        cx.focus(&conversation_view);
        cx.focus(&title_editor);

        cx.dispatch_action(editor::actions::DeleteLine);
        cx.simulate_input("My  Custom Title");

        cx.run_until_parked();

        assert_title(None, Some("My  Custom Title"), cx);
        assert!(connection.take_set_title_calls().is_empty());
        let response = connection.defer_next_title_response();
        cx.focus(&conversation_view);
        cx.run_until_parked();
        assert_eq!(
            connection.take_set_title_calls(),
            vec![(session_id, "My  Custom Title".into())]
        );
        response
            .send(Ok("My Custom Title".into()))
            .expect("reply to rename");
        cx.run_until_parked();
        assert_title(Some("My Custom Title"), None, cx);

        cx.focus(&conversation_view);
        for title in [Some("Renamed in another client"), None] {
            thread.update(cx, |thread, cx| {
                let title = title
                    .map(|title| MaybeUndefined::Value(title.into()))
                    .unwrap_or(MaybeUndefined::Null);
                thread.update_session_info(acp_v2::SessionInfoUpdate::new().title(title), cx);
            });
            cx.run_until_parked();
            assert_title(title, None, cx);
            assert!(connection.take_set_title_calls().is_empty());
        }
    }

    #[gpui::test]
    async fn test_empty_title_edit_restores_local_title(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let title_editor = active_thread(&conversation_view, cx)
            .read_with(cx, |view, _| view.title_editor.clone());
        let thread_id = conversation_view.read_with(cx, |view, _| view.thread_id);
        let store = cx.read(ThreadMetadataStore::global);
        store.update(cx, |store, cx| {
            store.set_title_override(thread_id, "Previous local title".into(), cx);
        });
        cx.run_until_parked();

        cx.focus(&title_editor);
        cx.dispatch_action(editor::actions::SelectAll);
        cx.simulate_input("ab");
        cx.dispatch_action(editor::actions::Backspace);
        cx.run_until_parked();
        cx.dispatch_action(editor::actions::Backspace);
        cx.run_until_parked();
        assert_eq!(title_editor.read_with(cx, |editor, cx| editor.text(cx)), "");
        cx.focus(&conversation_view);
        cx.run_until_parked();

        assert!(connection.take_set_title_calls().is_empty());
        assert_eq!(
            title_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "Previous local title"
        );
        store.read_with(cx, |store, _| {
            assert_eq!(
                store.entry(thread_id).unwrap().title_override.as_deref(),
                Some("Previous local title")
            );
        });

        let response = connection.defer_next_title_response();
        cx.focus(&title_editor);
        cx.dispatch_action(editor::actions::SelectAll);
        cx.simulate_input("First  title");
        cx.focus(&conversation_view);
        cx.run_until_parked();
        let calls = connection.take_set_title_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "First  title");

        cx.focus(&title_editor);
        cx.dispatch_action(editor::actions::SelectAll);
        cx.simulate_input("Second");
        cx.dispatch_action(editor::actions::DeleteLine);
        cx.run_until_parked();
        response
            .send(Ok("First title".into()))
            .expect("finish the earlier rename");
        cx.run_until_parked();
        assert_eq!(title_editor.read_with(cx, |editor, cx| editor.text(cx)), "");
        cx.focus(&conversation_view);
        cx.run_until_parked();
        assert!(connection.take_set_title_calls().is_empty());
        assert_eq!(
            title_editor.read_with(cx, |editor, cx| editor.text(cx)),
            "First title"
        );
        store.read_with(cx, |store, _| {
            let metadata = store.entry(thread_id).unwrap();
            assert_eq!(metadata.title.as_deref(), Some("First title"));
            assert!(metadata.title_override.is_none());
        });
    }

    #[gpui::test]
    async fn test_max_tokens_error_is_rendered(cx: &mut TestAppContext) {
        init_test(cx);

        let connection = StubAgentConnection::new();

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Some prompt", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        let session_id = conversation_view.read_with(cx, |view, cx| {
            view.active_thread()
                .unwrap()
                .read(cx)
                .thread
                .read(cx)
                .session_id()
                .clone()
        });

        cx.run_until_parked();

        cx.update(|_, _cx| {
            connection.end_turn(session_id, acp_v1::StopReason::MaxTokens);
        });

        cx.run_until_parked();

        conversation_view.read_with(cx, |conversation_view, cx| {
            let state = conversation_view.active_thread().unwrap();
            let error = &state.read(cx).thread_error;
            assert!(
                matches!(error, Some(ThreadError::MaxOutputTokens)),
                "Expected ThreadError::MaxOutputTokens, got: {:?}",
                error.is_some()
            );
        });
    }

    fn create_test_acp_thread(
        parent_session_id: Option<acp_v2::SessionId>,
        session_id: &str,
        connection: Rc<dyn AgentConnection>,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Entity<AcpThread> {
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        cx.new(|cx| {
            AcpThread::new(
                parent_session_id,
                None,
                None,
                connection,
                project,
                action_log,
                acp_v2::SessionId::new(session_id),
                watch::Receiver::constant(acp_v2::PromptCapabilities::new()),
                cx,
            )
        })
    }

    fn request_test_tool_authorization(
        thread: &Entity<AcpThread>,
        tool_call_id: &str,
        option_id: &str,
        cx: &mut TestAppContext,
    ) -> Task<acp_thread::RequestPermissionOutcome> {
        request_test_tool_authorization_with_options(
            thread,
            tool_call_id,
            PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
                acp_v2::PermissionOptionId::new(option_id),
                "Allow",
                acp_v2::PermissionOptionKind::AllowOnce,
            )]),
            cx,
        )
        .1
    }

    fn request_test_tool_authorization_with_options(
        thread: &Entity<AcpThread>,
        tool_call_id: &str,
        options: PermissionOptions,
        cx: &mut TestAppContext,
    ) -> (
        PermissionRequestId,
        Task<acp_thread::RequestPermissionOutcome>,
    ) {
        let tool_call_id = acp_v2::ToolCallId::new(tool_call_id);
        let label = format!("Tool {tool_call_id}");
        cx.update(|cx| {
            thread.update(cx, |thread, cx| {
                thread
                    .request_tool_call_authorization_with_id(
                        acp_v1::ToolCall::new(acp_v1::ToolCallId::new(tool_call_id.0), label)
                            .kind(acp_v1::ToolKind::Edit)
                            .into(),
                        options,
                        acp_thread::AuthorizationKind::PermissionGrant,
                        cx,
                    )
                    .expect("permission request should succeed")
            })
        })
    }

    fn select_embedded_child_permission(
        child_view: &Entity<ThreadView>,
        with_patterns: bool,
        cx: &mut VisualTestContext,
    ) {
        let handle = child_view.read_with(cx, |view, _| view.permission_dropdown_handle.clone());
        cx.update(|window, cx| handle.show(window, cx));
        cx.run_until_parked();
        assert!(
            handle.is_deployed(),
            "the embedded child's dropdown should open"
        );
        let choice = cx
            .debug_bounds("MENU_ITEM-Always for terminal")
            .expect("the rendered dropdown should offer the terminal-wide choice");
        cx.simulate_click(choice.center(), gpui::Modifiers::default());
        cx.run_until_parked();

        if with_patterns {
            let pattern = cx
                .debug_bounds("MENU_ITEM-Always for `cargo test` commands")
                .expect("the rendered persistent dropdown should offer the cargo pattern");
            cx.simulate_click(pattern.center(), gpui::Modifiers::default());
            cx.run_until_parked();
            // Toggling `sort` on and off must leave only `cargo test` checked.
            for _ in 0..2 {
                let pattern = cx
                    .debug_bounds("MENU_ITEM-Always for `sort` commands")
                    .expect("the rendered persistent dropdown should offer the sort pattern");
                cx.simulate_click(pattern.center(), gpui::Modifiers::default());
                cx.run_until_parked();
            }
            cx.update(|_, cx| handle.hide(cx));
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn test_embedded_child_permission_selection_uses_conversation_and_cleans_up(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        cx.update(|_, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });
        let root_view = active_thread(&conversation_view, cx);
        let (root, conversation) = root_view.read_with(cx, |view, _| {
            (view.thread.clone(), view.conversation.clone())
        });
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let child_session_id = acp_v2::SessionId::new("embedded-permission-child");
        let child_view = conversation_view.update_in(cx, |view, window, cx| {
            let child = create_test_acp_thread(
                Some(root_session_id.clone()),
                child_session_id.0.as_ref(),
                Rc::new(StubAgentConnection::new()),
                view.project.clone(),
                cx,
            );
            conversation.update(cx, |conversation, cx| {
                conversation.register_thread(child.clone(), cx);
            });
            let child_view =
                view.new_thread_view(child, conversation.clone(), false, None, window, cx);
            view.as_connected_mut()
                .expect("conversation should be connected")
                .threads
                .insert(child_session_id.clone(), child_view.clone());
            child_view
        });
        let child = child_view.read_with(cx, |view, _| view.thread.clone());
        let parent_options =
            ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo build".into()])
                .build_permission_options();
        let (parent_id, parent_response) = request_test_tool_authorization_with_options(
            &root,
            "unrelated-parent",
            parent_options,
            cx,
        );
        root.update(cx, |thread, cx| {
            let mut spawn = acp_v1::ToolCall::new("spawn-child", "Running child")
                .name("spawn_agent")
                .kind(acp_v1::ToolKind::Other)
                .status(acp_v1::ToolCallStatus::InProgress);
            spawn.meta = Some(acp_v1::Meta::from_iter([(
                acp_thread::SUBAGENT_SESSION_INFO_META_KEY.into(),
                serde_json::to_value(acp_thread::SubagentSessionInfo {
                    session_id: child_session_id.clone(),
                    message_start_index: 0,
                    message_end_index: None,
                })
                .expect("subagent session info should serialize"),
            )]));
            thread
                .handle_session_update(acp_v1::SessionUpdate::ToolCall(spawn), cx)
                .expect("running subagent tool should be accepted");
        });
        cx.run_until_parked();
        cx.focus(&root_view);
        cx.dispatch_action(crate::SelectPermissionGranularity {
            tool_call_id: "unrelated-parent".into(),
            request_id: Some(parent_id),
            session_id: Some(root_session_id.0.to_string()),
            index: 0,
        });
        cx.run_until_parked();

        let mut child_request_ids = HashSet::default();
        for with_patterns in [false, true] {
            let command = if with_patterns {
                "cargo test | sort"
            } else {
                "cargo build"
            };
            let options = ToolPermissionContext::new(TerminalTool::NAME, vec![command.into()])
                .build_permission_options();
            let expected_outcome = if with_patterns {
                options
                    .build_outcome_for_checked_patterns(&[0], true)
                    .expect("the cargo pattern should have an outcome")
            } else {
                let PermissionOptions::Dropdown(choices) = &options else {
                    panic!("single-command permission should use the simple dropdown");
                };
                choices
                    .first()
                    .expect("terminal-wide choice")
                    .build_outcome(true)
            };
            for resolution in 0..6 {
                let (request_id, response) = request_test_tool_authorization_with_options(
                    &child,
                    "reused-child-tool",
                    options.clone(),
                    cx,
                );
                assert!(child_request_ids.insert(request_id));
                cx.run_until_parked();
                assert!(
                    cx.debug_bounds("PERMISSION_BUTTONS-embedded-permission-child-Only this time")
                        .is_some(),
                    "the running child card should display a fresh default selection in the root"
                );
                assert_eq!(
                    active_thread(&conversation_view, cx),
                    root_view,
                    "the child controls must remain embedded, not in a standalone child view"
                );
                select_embedded_child_permission(&child_view, with_patterns, cx);
                conversation.read_with(cx, |conversation, _| {
                    let selection = conversation
                        .permission_selections
                        .get(&request_id)
                        .expect("embedded controls must write to the shared owner");
                    if with_patterns {
                        assert!(
                            matches!(selection, thread_view::PermissionSelection::SelectedPatterns(checked) if checked == &[0])
                        );
                    } else {
                        assert_eq!(selection.choice_index(), Some(0));
                    }
                    assert_eq!(conversation.permission_selections.len(), 2);
                });
                let selected_buttons = cx
                    .debug_bounds(if with_patterns {
                        "PERMISSION_BUTTONS-embedded-permission-child-Always for selected commands"
                    } else {
                        "PERMISSION_BUTTONS-embedded-permission-child-Always for terminal"
                    })
                    .expect("the embedded card must render the shared selection");

                match resolution % 3 {
                    0 => {
                        cx.simulate_click(
                            point(
                                selected_buttons.left() + px(24.0),
                                selected_buttons.center().y,
                            ),
                            gpui::Modifiers::default(),
                        );
                        cx.run_until_parked();
                        let acp_thread::RequestPermissionOutcome::Selected(outcome) =
                            response.await
                        else {
                            panic!("the embedded Allow button should authorize the child request");
                        };
                        assert_eq!(outcome.option_id, expected_outcome.option_id);
                        assert_eq!(outcome.option_kind, expected_outcome.option_kind);
                        match (&outcome.params, &expected_outcome.params) {
                            (None, None) => {}
                            (
                                Some(acp_thread::SelectedPermissionParams::Terminal { patterns }),
                                Some(acp_thread::SelectedPermissionParams::Terminal {
                                    patterns: expected,
                                }),
                            ) => assert_eq!(patterns, expected),
                            _ => panic!(
                                "the child outcome should contain only the selected patterns"
                            ),
                        }
                    }
                    1 => {
                        child.update(cx, |thread, cx| {
                            thread.cancel_permission_request(request_id, cx);
                        });
                        cx.run_until_parked();
                        assert!(matches!(
                            response.await,
                            acp_thread::RequestPermissionOutcome::Cancelled
                        ));
                    }
                    _ => {
                        let (successor_id, successor_response) =
                            request_test_tool_authorization_with_options(
                                &child,
                                "reused-child-tool",
                                options.clone(),
                                cx,
                            );
                        assert!(child_request_ids.insert(successor_id));
                        cx.run_until_parked();
                        assert!(matches!(
                            response.await,
                            acp_thread::RequestPermissionOutcome::Cancelled
                        ));
                        conversation.read_with(cx, |conversation, cx| {
                            assert!(!conversation.permission_selections.contains_key(&request_id));
                            assert!(
                                !conversation
                                    .permission_selections
                                    .contains_key(&successor_id)
                            );
                            assert!(
                                conversation
                                    .permission_request(&child_session_id, successor_id, cx)
                                    .is_some()
                            );
                            assert_eq!(conversation.permission_selections.len(), 1);
                        });
                        assert!(
                            cx.debug_bounds(
                                "PERMISSION_BUTTONS-embedded-permission-child-Only this time"
                            )
                            .is_some(),
                            "a superseding request must not inherit the previous UUID's selection"
                        );
                        select_embedded_child_permission(&child_view, with_patterns, cx);
                        child.update(cx, |thread, cx| {
                            thread.cancel_permission_request(successor_id, cx);
                        });
                        cx.run_until_parked();
                        assert!(matches!(
                            successor_response.await,
                            acp_thread::RequestPermissionOutcome::Cancelled
                        ));
                    }
                }
                cx.run_until_parked();
                conversation.read_with(cx, |conversation, cx| {
                    assert_eq!(conversation.permission_selections.len(), 1);
                    assert_eq!(
                        conversation
                            .permission_selections
                            .get(&parent_id)
                            .and_then(|selection| selection.choice_index()),
                        Some(0),
                        "child cleanup must leave the unrelated parent's selection intact"
                    );
                    assert!(
                        conversation
                            .permission_request(&root_session_id, parent_id, cx)
                            .is_some()
                    );
                    assert!(
                        child_request_ids
                            .iter()
                            .all(|id| !conversation.permission_selections.contains_key(id)),
                        "reused child tool IDs must not accumulate selection entries under old UUIDs"
                    );
                    assert_eq!(
                        conversation.pending_tool_call_count_for_session(&child_session_id, cx),
                        0
                    );
                });
            }
        }
        root.update(cx, |thread, cx| {
            thread.cancel_permission_request(parent_id, cx);
        });
        cx.run_until_parked();
        assert!(matches!(
            parent_response.await,
            acp_thread::RequestPermissionOutcome::Cancelled
        ));
        conversation.read_with(cx, |conversation, _| {
            assert!(conversation.permission_selections.is_empty());
        });
    }

    #[gpui::test]
    async fn test_dropped_permission_waiter_selection_and_cancel_cleanup(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let options = ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo build".into()])
            .build_permission_options();

        for cancel in [false, true] {
            let (request_id, response) = thread.update(cx, |thread, cx| {
                thread
                    .request_tool_call_authorization_with_id(
                        acp_v1::ToolCall::new("dropped-waiter", "Run cargo build")
                            .kind(acp_v1::ToolKind::Execute)
                            .into(),
                        options.clone(),
                        acp_thread::AuthorizationKind::PermissionGrant,
                        cx,
                    )
                    .expect("permission request should succeed")
            });
            drop(response);
            cx.run_until_parked();
            conversation_view.update_in(cx, |_, window, cx| {
                window.dispatch_action(
                    crate::SelectPermissionGranularity {
                        tool_call_id: "dropped-waiter".into(),
                        request_id: Some(request_id),
                        session_id: Some(session_id.0.to_string()),
                        index: 0,
                    }
                    .boxed_clone(),
                    cx,
                );
            });
            cx.run_until_parked();
            thread_view.read_with(cx, |view, cx| {
                assert_eq!(
                    view.conversation
                        .read(cx)
                        .permission_selections
                        .get(&request_id)
                        .and_then(|selection| selection.choice_index()),
                    Some(0)
                );
                assert_eq!(
                    view.conversation
                        .read(cx)
                        .pending_tool_call_count_for_session(&session_id, cx),
                    1
                );
            });

            if cancel {
                thread.update(cx, |thread, cx| {
                    thread.cancel_permission_request(request_id, cx)
                });
            } else {
                conversation_view.update_in(cx, |_, window, cx| {
                    window.dispatch_action(AllowOnce.boxed_clone(), cx);
                });
            }
            cx.run_until_parked();
            thread_view.read_with(cx, |view, cx| {
                assert!(
                    !view
                        .conversation
                        .read(cx)
                        .permission_selections
                        .contains_key(&request_id)
                );
                assert!(
                    view.thread
                        .read(cx)
                        .permission_request(request_id)
                        .is_none()
                );
                assert!(
                    view.thread
                        .read(cx)
                        .tool_call(&"dropped-waiter".into())
                        .expect("tool call remains")
                        .1
                        .authorization_id()
                        .is_none()
                );
                assert_eq!(
                    view.conversation
                        .read(cx)
                        .pending_tool_call_count_for_session(&session_id, cx),
                    0
                );
                assert!(
                    view.conversation
                        .read(cx)
                        .pending_tool_call(&session_id, cx)
                        .is_none()
                );
            });
        }
    }

    #[gpui::test]
    async fn test_permission_action_rejects_unknown_kinds(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());

        for (action_kind, option_kind) in [
            ("AllowOnce", acp_v2::PermissionOptionKind::AllowOnce),
            ("AllowAlways", acp_v2::PermissionOptionKind::AllowAlways),
            ("RejectOnce", acp_v2::PermissionOptionKind::RejectOnce),
            ("RejectAlways", acp_v2::PermissionOptionKind::RejectAlways),
        ] {
            let (request_id, response) = request_test_tool_authorization_with_options(
                &thread,
                "permission-action",
                PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
                    "selected",
                    "Select",
                    option_kind.clone(),
                )]),
                cx,
            );
            cx.run_until_parked();
            let action = crate::AuthorizeToolCall {
                tool_call_id: "permission-action".into(),
                request_id: Some(request_id),
                session_id: Some(session_id.0.to_string()),
                option_id: "selected".into(),
                option_kind: "UnknownPermissionKind".into(),
            };
            conversation_view.update_in(cx, |_, window, cx| {
                window.dispatch_action(action.boxed_clone(), cx);
            });
            cx.run_until_parked();
            thread.read_with(cx, |thread, _| {
                assert!(
                    thread.permission_request(request_id).is_some(),
                    "unknown action kinds must leave the request pending"
                );
            });

            conversation_view.update_in(cx, |_, window, cx| {
                window.dispatch_action(
                    crate::AuthorizeToolCall {
                        option_kind: action_kind.into(),
                        ..action.clone()
                    }
                    .boxed_clone(),
                    cx,
                );
            });
            cx.run_until_parked();
            let acp_thread::RequestPermissionOutcome::Selected(outcome) = response.await else {
                panic!("known permission action should select an option");
            };
            assert_eq!(
                outcome.option_id,
                acp_v2::PermissionOptionId::new("selected")
            );
            assert_eq!(outcome.option_kind, option_kind);
        }
    }

    #[gpui::test]
    async fn test_replaced_permission_ignores_captured_actions(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace(conversation_view.clone(), cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let first_response = request_test_tool_authorization(&thread, "reused-tool", "allow", cx);
        let first_id = thread.read_with(cx, |thread, _| {
            thread
                .permission_request_for_tool(&"reused-tool".into())
                .expect("first request")
                .id
        });
        let captured_action = crate::AuthorizeToolCall {
            tool_call_id: "reused-tool".into(),
            request_id: Some(first_id),
            session_id: Some(session_id.0.to_string()),
            option_id: "allow".into(),
            option_kind: "AllowOnce".into(),
        };
        let captured_selection = crate::SelectPermissionGranularity {
            tool_call_id: "reused-tool".into(),
            request_id: Some(first_id),
            session_id: Some(session_id.0.to_string()),
            index: 0,
        };
        cx.run_until_parked();
        conversation_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(captured_selection.boxed_clone(), cx);
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            assert!(
                view.conversation
                    .read(cx)
                    .permission_selections
                    .contains_key(&first_id)
            );
        });

        let second_response = request_test_tool_authorization(&thread, "reused-tool", "allow", cx);
        let second_id = thread.read_with(cx, |thread, _| {
            assert!(thread.permission_request(first_id).is_none());
            thread
                .permission_request_for_tool(&"reused-tool".into())
                .expect("successor request")
                .id
        });
        assert_ne!(first_id, second_id);
        assert!(matches!(
            first_response.await,
            acp_thread::RequestPermissionOutcome::Cancelled
        ));
        cx.run_until_parked();
        conversation_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(captured_selection.boxed_clone(), cx);
            window.dispatch_action(captured_action.boxed_clone(), cx);
        });
        thread.update(cx, |thread, cx| {
            thread.cancel_permission_request(first_id, cx)
        });
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            let conversation = view.conversation.read(cx);
            assert!(!conversation.permission_selections.contains_key(&first_id));
            assert!(!conversation.permission_selections.contains_key(&second_id));
            assert!(view.thread.read(cx).permission_request(second_id).is_some());
            assert_eq!(
                view.conversation
                    .read(cx)
                    .pending_tool_call_count_for_session(&session_id, cx),
                1
            );
        });

        conversation_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(
                crate::AuthorizeToolCall {
                    request_id: Some(second_id),
                    ..captured_action.clone()
                }
                .boxed_clone(),
                cx,
            );
        });
        cx.run_until_parked();
        assert!(matches!(second_response.await,
            acp_thread::RequestPermissionOutcome::Selected(outcome) if outcome.option_id == "allow".into()));
        thread_view.read_with(cx, |view, cx| {
            assert!(
                view.conversation
                    .read(cx)
                    .pending_tool_call(&session_id, cx)
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn test_conversation_multiple_tool_calls_fifo_ordering(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());

        let session_id = acp_v2::SessionId::new("session-1");
        let (thread, conversation) = cx.update(|cx| {
            let thread =
                create_test_acp_thread(None, "session-1", connection.clone(), project.clone(), cx);
            let conversation = cx.new(|cx| {
                let mut conversation = Conversation::default();
                conversation.register_thread(thread.clone(), cx);
                conversation
            });
            (thread, conversation)
        });

        let _task1 = request_test_tool_authorization(&thread, "tc-1", "allow-1", cx);
        let _task2 = request_test_tool_authorization(&thread, "tc-2", "allow-2", cx);

        cx.read(|cx| {
            let (_, tool_call_id, _) = conversation
                .read(cx)
                .pending_tool_call(&session_id, cx)
                .expect("Expected a pending tool call");
            assert_eq!(tool_call_id, acp_v2::ToolCallId::new("tc-1"));
        });

        cx.update(|cx| {
            conversation.update(cx, |conversation, cx| {
                conversation.authorize_tool_call(
                    session_id.clone(),
                    acp_v2::ToolCallId::new("tc-1"),
                    SelectedPermissionOutcome::new(
                        acp_v2::PermissionOptionId::new("allow-1"),
                        acp_v2::PermissionOptionKind::AllowOnce,
                    ),
                    cx,
                );
            });
        });

        cx.run_until_parked();

        cx.read(|cx| {
            let (_, tool_call_id, _) = conversation
                .read(cx)
                .pending_tool_call(&session_id, cx)
                .expect("Expected tc-2 to be pending after tc-1 was authorized");
            assert_eq!(tool_call_id, acp_v2::ToolCallId::new("tc-2"));
        });

        cx.update(|cx| {
            conversation.update(cx, |conversation, cx| {
                conversation.authorize_tool_call(
                    session_id.clone(),
                    acp_v2::ToolCallId::new("tc-2"),
                    SelectedPermissionOutcome::new(
                        acp_v2::PermissionOptionId::new("allow-2"),
                        acp_v2::PermissionOptionKind::AllowOnce,
                    ),
                    cx,
                );
            });
        });

        cx.run_until_parked();

        cx.read(|cx| {
            assert!(
                conversation
                    .read(cx)
                    .pending_tool_call(&session_id, cx)
                    .is_none(),
                "Expected no pending tool calls after both were authorized"
            );
        });
    }

    #[gpui::test]
    async fn test_late_permission_registration_uses_owner_order_and_counts(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());
        let root_session_id = acp_v2::SessionId::new("root");
        let child_session_id = acp_v2::SessionId::new("child");
        let (root, child) = cx.update(|cx| {
            let root =
                create_test_acp_thread(None, "root", connection.clone(), project.clone(), cx);
            let child = create_test_acp_thread(
                Some(root_session_id.clone()),
                "child",
                connection,
                project,
                cx,
            );
            child.update(cx, |thread, cx| {
                thread
                    .handle_session_update(
                        acp_v1::SessionUpdate::ToolCall(acp_v1::ToolCall::new(
                            "second",
                            "Second tool",
                        )),
                        cx,
                    )
                    .expect("tool presentation should be accepted");
            });
            (root, child)
        });
        drop(request_test_tool_authorization(
            &child, "first", "allow", cx,
        ));
        drop(request_test_tool_authorization(
            &child, "second", "allow", cx,
        ));
        let (first_id, second_id) = child.read_with(cx, |thread, _| {
            (
                thread
                    .permission_request_for_tool(&"first".into())
                    .expect("first request")
                    .id,
                thread
                    .permission_request_for_tool(&"second".into())
                    .expect("second request")
                    .id,
            )
        });
        let conversation = cx.update(|cx| {
            cx.new(|cx| {
                let mut conversation = Conversation::default();
                conversation.register_thread(root, cx);
                conversation.register_thread(child.clone(), cx);
                conversation
            })
        });
        cx.run_until_parked();
        conversation.read_with(cx, |conversation, cx| {
            assert_eq!(
                conversation.pending_tool_call_for_session(&child_session_id, cx),
                Some("first".into()),
                "Request order must not come from tool-entry order"
            );
            assert_eq!(
                conversation.pending_tool_call_count_for_session(&child_session_id, cx),
                2
            );
            assert_eq!(
                conversation.subagents_awaiting_permission(cx),
                vec![(child_session_id.clone(), 2)]
            );
            assert_eq!(
                conversation
                    .pending_tool_call(&root_session_id, cx)
                    .expect("child is discoverable")
                    .0,
                child_session_id
            );
        });
        cx.update(|cx| {
            child.update(cx, |thread, cx| {
                thread.cancel_permission_request(first_id, cx)
            });
            let conversation = conversation.read(cx);
            assert_eq!(
                conversation.pending_tool_call_for_session(&child_session_id, cx),
                Some("second".into())
            );
            assert_eq!(
                conversation.pending_tool_call_count_for_session(&child_session_id, cx),
                1
            );
            assert_eq!(
                conversation.subagents_awaiting_permission(cx),
                vec![(child_session_id.clone(), 1)]
            );
        });
        cx.update(|cx| {
            child.update(cx, |thread, cx| {
                thread.cancel_permission_request(second_id, cx)
            });
            let conversation = conversation.read(cx);
            assert!(
                conversation
                    .pending_tool_call(&root_session_id, cx)
                    .is_none()
            );
            assert_eq!(
                conversation.pending_tool_call_count_for_session(&child_session_id, cx),
                0
            );
            assert!(conversation.subagents_awaiting_permission(cx).is_empty());
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_interleaved_permission_requests_preserve_session_buckets(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());
        let root_session_id = acp_v2::SessionId::new("root");
        let child_session_id = acp_v2::SessionId::new("child");
        let (root, child, conversation) = cx.update(|cx| {
            let root =
                create_test_acp_thread(None, "root", connection.clone(), project.clone(), cx);
            let child = create_test_acp_thread(
                Some(root_session_id.clone()),
                "child",
                connection,
                project,
                cx,
            );
            let conversation = cx.new(|cx| {
                let mut conversation = Conversation::default();
                conversation.register_thread(root.clone(), cx);
                conversation.register_thread(child.clone(), cx);
                conversation
            });
            (root, child, conversation)
        });
        drop(request_test_tool_authorization(
            &root, "root-a1", "allow", cx,
        ));
        drop(request_test_tool_authorization(
            &child, "child-b1", "allow", cx,
        ));
        drop(request_test_tool_authorization(
            &root, "root-a2", "allow", cx,
        ));
        cx.run_until_parked();

        for expected_tool in ["root-a1", "root-a2", "child-b1"] {
            let (session_id, request_id) = conversation.read_with(cx, |conversation, cx| {
                let (session_id, request) = conversation
                    .pending_permission_request(&root_session_id, cx)
                    .expect("next grouped request");
                assert_eq!(request.legacy_tool_call_id(), Some(&expected_tool.into()));
                if expected_tool.starts_with("root") {
                    assert_eq!(session_id, root_session_id);
                    assert_eq!(
                        conversation.pending_tool_call_for_session(&child_session_id, cx),
                        Some("child-b1".into())
                    );
                } else {
                    assert_eq!(session_id, child_session_id);
                }
                (session_id, request.id)
            });
            let owner = if session_id == root_session_id {
                &root
            } else {
                &child
            };
            cx.update(|cx| {
                owner.update(cx, |thread, cx| {
                    thread.cancel_permission_request(request_id, cx)
                })
            });
            cx.run_until_parked();
        }
        conversation.read_with(cx, |conversation, cx| {
            assert!(
                conversation
                    .pending_tool_call(&root_session_id, cx)
                    .is_none()
            );
            assert_eq!(
                conversation.pending_tool_call_count_for_session(&root_session_id, cx),
                0
            );
            assert_eq!(
                conversation.pending_tool_call_count_for_session(&child_session_id, cx),
                0
            );
        });
    }

    #[gpui::test]
    async fn test_conversation_subagent_scoped_pending_tool_call(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());

        let parent_session_id = acp_v2::SessionId::new("parent");
        let subagent_session_id = acp_v2::SessionId::new("subagent");
        let (parent_thread, subagent_thread, conversation) = cx.update(|cx| {
            let parent_thread =
                create_test_acp_thread(None, "parent", connection.clone(), project.clone(), cx);
            let subagent_thread = create_test_acp_thread(
                Some(acp_v2::SessionId::new("parent")),
                "subagent",
                connection.clone(),
                project.clone(),
                cx,
            );
            let conversation = cx.new(|cx| {
                let mut conversation = Conversation::default();
                conversation.register_thread(parent_thread.clone(), cx);
                conversation.register_thread(subagent_thread.clone(), cx);
                conversation
            });
            (parent_thread, subagent_thread, conversation)
        });

        let _parent_task =
            request_test_tool_authorization(&parent_thread, "parent-tc", "allow-parent", cx);
        let _subagent_task =
            request_test_tool_authorization(&subagent_thread, "subagent-tc", "allow-subagent", cx);

        // Querying with the subagent's session ID returns only the
        // subagent's own tool call (subagent path is scoped to its session)
        cx.read(|cx| {
            let (returned_session_id, tool_call_id, _) = conversation
                .read(cx)
                .pending_tool_call(&subagent_session_id, cx)
                .expect("Expected subagent's pending tool call");
            assert_eq!(returned_session_id, subagent_session_id);
            assert_eq!(tool_call_id, acp_v2::ToolCallId::new("subagent-tc"));
        });

        // Querying with the parent's session ID returns the first pending
        // request in FIFO order across all sessions
        cx.read(|cx| {
            let (returned_session_id, tool_call_id, _) = conversation
                .read(cx)
                .pending_tool_call(&parent_session_id, cx)
                .expect("Expected a pending tool call from parent query");
            assert_eq!(returned_session_id, parent_session_id);
            assert_eq!(tool_call_id, acp_v2::ToolCallId::new("parent-tc"));
        });
    }

    #[gpui::test]
    async fn test_conversation_discovers_permission_pending_before_subagent_registration(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());
        let parent_session_id = acp_v2::SessionId::new("parent");
        let subagent_session_id = acp_v2::SessionId::new("subagent");
        let (subagent_thread, conversation) = cx.update(|cx| {
            let parent_thread =
                create_test_acp_thread(None, "parent", connection.clone(), project.clone(), cx);
            let subagent_thread = create_test_acp_thread(
                Some(parent_session_id.clone()),
                "subagent",
                connection,
                project,
                cx,
            );
            let conversation = cx.new(|cx| {
                let mut conversation = Conversation::default();
                conversation.register_thread(parent_thread, cx);
                conversation
            });
            (subagent_thread, conversation)
        });

        let _resolved_response =
            request_test_tool_authorization(&subagent_thread, "resolved-tool", "allow-child", cx);
        subagent_thread.update(cx, |thread, cx| {
            thread.authorize_tool_call(
                acp_v2::ToolCallId::new("resolved-tool"),
                SelectedPermissionOutcome::new(
                    acp_v2::PermissionOptionId::new("allow-child"),
                    acp_v2::PermissionOptionKind::AllowOnce,
                ),
                cx,
            );
        });
        let _response =
            request_test_tool_authorization(&subagent_thread, "child-tool", "allow-child", cx);
        cx.run_until_parked();
        assert!(subagent_thread.read_with(cx, |thread, _| thread.is_waiting_for_confirmation()));
        let _queued_response = cx.update(|cx| {
            let response = subagent_thread.update(cx, |thread, cx| {
                thread
                    .request_tool_call_authorization(
                        acp_v1::ToolCall::new("queued-tool", "Queued permission").into(),
                        PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
                            "allow-child",
                            "Allow",
                            acp_v2::PermissionOptionKind::AllowOnce,
                        )]),
                        acp_thread::AuthorizationKind::PermissionGrant,
                        cx,
                    )
                    .expect("queued permission request should succeed")
            });
            // Its request event is still queued when the initial state is read.
            conversation.update(cx, |conversation, cx| {
                conversation.register_thread(subagent_thread.clone(), cx);
            });
            response
        });
        let _later_response =
            request_test_tool_authorization(&subagent_thread, "later-tool", "allow-child", cx);

        for (tool_id, pending_count) in [("child-tool", 3), ("queued-tool", 2), ("later-tool", 1)] {
            let tool_id = acp_v2::ToolCallId::new(tool_id);
            conversation.read_with(cx, |conversation, cx| {
                assert_eq!(
                    conversation.pending_tool_call_for_session(&subagent_session_id, cx),
                    Some(tool_id.clone())
                );
                let (session_id, pending_tool_id, _) = conversation
                    .pending_tool_call(&parent_session_id, cx)
                    .expect("the root should discover the child's pending request");
                assert_eq!(session_id, subagent_session_id);
                assert_eq!(pending_tool_id, tool_id);
                assert_eq!(
                    conversation.subagents_awaiting_permission(cx),
                    vec![(subagent_session_id.clone(), pending_count)]
                );
            });
            conversation.update(cx, |conversation, cx| {
                conversation.authorize_tool_call(
                    subagent_session_id.clone(),
                    tool_id,
                    SelectedPermissionOutcome::new(
                        acp_v2::PermissionOptionId::new("allow-child"),
                        acp_v2::PermissionOptionKind::AllowOnce,
                    ),
                    cx,
                );
            });
            cx.run_until_parked();
        }
        conversation.read_with(cx, |conversation, cx| {
            assert!(
                conversation
                    .pending_tool_call(&parent_session_id, cx)
                    .is_none()
            );
            assert!(conversation.subagents_awaiting_permission(cx).is_empty());
        });
    }

    #[gpui::test]
    async fn test_conversation_parent_pending_tool_call_returns_first_across_threads(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());

        let session_id_a = acp_v2::SessionId::new("thread-a");
        let session_id_b = acp_v2::SessionId::new("thread-b");
        let (thread_a, thread_b, conversation) = cx.update(|cx| {
            let thread_a =
                create_test_acp_thread(None, "thread-a", connection.clone(), project.clone(), cx);
            let thread_b =
                create_test_acp_thread(None, "thread-b", connection.clone(), project.clone(), cx);
            let conversation = cx.new(|cx| {
                let mut conversation = Conversation::default();
                conversation.register_thread(thread_a.clone(), cx);
                conversation.register_thread(thread_b.clone(), cx);
                conversation
            });
            (thread_a, thread_b, conversation)
        });

        let _task_a = request_test_tool_authorization(&thread_a, "tc-a", "allow-a", cx);
        let _task_b = request_test_tool_authorization(&thread_b, "tc-b", "allow-b", cx);

        // Both threads are non-subagent, so pending_tool_call always returns
        // the first entry from permission_requests (FIFO across all sessions)
        cx.read(|cx| {
            let (returned_session_id, tool_call_id, _) = conversation
                .read(cx)
                .pending_tool_call(&session_id_a, cx)
                .expect("Expected a pending tool call");
            assert_eq!(returned_session_id, session_id_a);
            assert_eq!(tool_call_id, acp_v2::ToolCallId::new("tc-a"));
        });

        // Querying with thread-b also returns thread-a's tool call,
        // because non-subagent queries always use permission_requests.first()
        cx.read(|cx| {
            let (returned_session_id, tool_call_id, _) = conversation
                .read(cx)
                .pending_tool_call(&session_id_b, cx)
                .expect("Expected a pending tool call from thread-b query");
            assert_eq!(
                returned_session_id, session_id_a,
                "Non-subagent queries always return the first pending request in FIFO order"
            );
            assert_eq!(tool_call_id, acp_v2::ToolCallId::new("tc-a"));
        });

        // After authorizing thread-a's tool call, thread-b's becomes first
        cx.update(|cx| {
            conversation.update(cx, |conversation, cx| {
                conversation.authorize_tool_call(
                    session_id_a.clone(),
                    acp_v2::ToolCallId::new("tc-a"),
                    SelectedPermissionOutcome::new(
                        acp_v2::PermissionOptionId::new("allow-a"),
                        acp_v2::PermissionOptionKind::AllowOnce,
                    ),
                    cx,
                );
            });
        });

        cx.run_until_parked();

        cx.read(|cx| {
            let (returned_session_id, tool_call_id, _) = conversation
                .read(cx)
                .pending_tool_call(&session_id_b, cx)
                .expect("Expected thread-b's tool call after thread-a's was authorized");
            assert_eq!(returned_session_id, session_id_b);
            assert_eq!(tool_call_id, acp_v2::ToolCallId::new("tc-b"));
        });
    }

    fn generic_permission_prompt(
        thread: &Entity<AcpThread>,
        subject: Option<serde_json::Value>,
        cx: &mut VisualTestContext,
    ) -> acp_v2::RequestPermissionRequest {
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().0.to_string());
        serde_json::from_value(serde_json::json!({
            "sessionId": session_id,
            "title": "**Permission title**",
            "description": "`Permission description`",
            "subject": subject,
            "options": [
                {"optionId": "once", "name": "This time", "kind": "allow_once"},
                {"optionId": "always", "name": "Remember", "kind": "allow_always"},
                {"optionId": "reject", "name": "No", "kind": "reject_once"},
                {"optionId": "reject-always", "name": "Never", "kind": "reject_always"},
                {"optionId": "custom", "name": "Ask elsewhere", "kind": "_custom"}
            ],
            "_meta": {"source": "agent", "opaque": [1, 2]}
        }))
        .expect("generic permission fixture should match the SDK schema")
    }

    fn request_test_generic_permission(
        thread: &Entity<AcpThread>,
        request: acp_v2::RequestPermissionRequest,
        cx: &mut VisualTestContext,
    ) -> (PermissionRequestId, Task<acp_v2::RequestPermissionOutcome>) {
        thread.update(cx, |thread, cx| {
            thread
                .request_permission(request, cx)
                .expect("generic permission request")
        })
    }

    fn click_generic_permission(
        request_id: PermissionRequestId,
        option_id: Option<&str>,
        cx: &mut VisualTestContext,
    ) {
        let selector = match option_id {
            Some(option_id) => format!("generic-permission-option-{request_id:?}-{option_id}"),
            None => format!("generic-permission-cancel-{request_id:?}"),
        };
        let bounds = cx
            .debug_bounds(Box::leak(selector.into_boxed_str()))
            .expect("rendered permission control");
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    }

    fn upsert_permission_test_tool(
        thread: &Entity<AcpThread>,
        tool_call_id: &str,
        cx: &mut VisualTestContext,
    ) {
        let update = serde_json::from_value(serde_json::json!({
            "toolCallId": tool_call_id,
            "title": "Write permission smoke",
            "kind": "edit",
            "status": "in_progress",
        }))
        .expect("tool fixture");
        thread
            .update(cx, |thread, cx| thread.upsert_wire_tool_call(update, cx))
            .expect("tool update");
    }

    #[gpui::test]
    async fn test_generic_tool_permissions_attach_to_existing_tool(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        upsert_permission_test_tool(&thread, "permission-tool", cx);
        cx.run_until_parked();
        let request = generic_permission_prompt(
            &thread,
            Some(serde_json::json!({
                "type": "tool_call", "toolCall": {"toolCallId": "permission-tool"}
            })),
            cx,
        );
        let (first_id, first_response) =
            request_test_generic_permission(&thread, request.clone(), cx);
        let (second_id, second_response) =
            request_test_generic_permission(&thread, request.clone(), cx);
        cx.run_until_parked();
        let card = cx
            .debug_bounds("tool-call-permission-tool-standalone")
            .expect("existing tool card");
        for request_id in [first_id, second_id] {
            let selector = Box::leak(
                format!("generic-permission-option-{request_id:?}-custom").into_boxed_str(),
            );
            let control = cx.debug_bounds(selector).expect("attached choice");
            assert!(control.top() >= card.top() && control.bottom() <= card.bottom());
            assert!(control.left() >= card.left() && control.right() <= card.right());
        }
        assert!(cx.debug_bounds("standalone-generic-permissions").is_none());
        thread.read_with(cx, |thread, _| {
            let (_, tool) = thread.tool_call(&"permission-tool".into()).expect("tool");
            assert!(tool.authorization_id().is_none());
            assert_eq!(tool.status(), acp_thread::ToolCallStatus::InProgress);
            assert_eq!(thread.entries().len(), 1);
        });
        click_generic_permission(second_id, Some("custom"), cx);
        assert_eq!(
            second_response.await,
            acp_v2::RequestPermissionOutcome::Selected(acp_v2::SelectedPermissionOutcome::new(
                "custom"
            ))
        );
        thread.read_with(cx, |thread, _| {
            assert!(thread.permission_request(first_id).is_some());
            assert!(thread.permission_request(second_id).is_none());
        });
        click_generic_permission(first_id, None, cx);
        assert_eq!(
            first_response.await,
            acp_v2::RequestPermissionOutcome::Cancelled(Default::default())
        );
        thread.read_with(cx, |thread, _| {
            let (_, tool) = thread.tool_call(&"permission-tool".into()).expect("tool");
            assert_eq!(tool.status(), acp_thread::ToolCallStatus::InProgress);
        });
    }

    #[gpui::test]
    async fn test_generic_tool_permission_attaches_to_the_tool_its_subject_creates(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let request = generic_permission_prompt(
            &thread,
            Some(serde_json::json!({
                "type": "tool_call", "toolCall": {"toolCallId": "late-permission-tool"}
            })),
            cx,
        );
        let (request_id, response) = request_test_generic_permission(&thread, request, cx);
        cx.run_until_parked();
        thread.read_with(cx, |thread, _| assert_eq!(thread.entries().len(), 1));
        assert!(cx.debug_bounds("standalone-generic-permissions").is_none());
        assert!(
            cx.debug_bounds("tool-call-late-permission-tool-standalone")
                .is_some()
        );
        click_generic_permission(request_id, Some("reject"), cx);
        assert_eq!(
            response.await,
            acp_v2::RequestPermissionOutcome::Selected(acp_v2::SelectedPermissionOutcome::new(
                "reject"
            ))
        );
        thread.read_with(cx, |thread, _| assert_eq!(thread.entries().len(), 1));
    }

    #[gpui::test]
    async fn test_generic_tool_permission_floats_only_when_offscreen(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        upsert_permission_test_tool(&thread, "floating-permission-tool", cx);
        thread.update(cx, |thread, cx| {
            thread
                .handle_session_update(
                    acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                        "More content\n\n".repeat(100).into(),
                    )),
                    cx,
                )
                .expect("following message");
        });
        let request = generic_permission_prompt(
            &thread,
            Some(serde_json::json!({
                "type": "tool_call", "toolCall": {"toolCallId": "floating-permission-tool"}
            })),
            cx,
        );
        let (request_id, response) = request_test_generic_permission(&thread, request, cx);
        cx.run_until_parked();
        thread_view.update(cx, |view, cx| {
            view.list_state.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.0),
            });
            cx.notify();
        });
        cx.run_until_parked();
        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_none()
            );
        });
        thread_view.update(cx, |view, cx| {
            view.list_state.scroll_to_end();
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("tool-call-floating-permission-tool-floating")
                .is_some()
        );
        click_generic_permission(request_id, Some("once"), cx);
        assert_eq!(
            response.await,
            acp_v2::RequestPermissionOutcome::Selected(acp_v2::SelectedPermissionOutcome::new(
                "once"
            ))
        );
        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_none()
            );
        });
    }

    #[gpui::test]
    async fn test_generic_tool_permission_with_multiple_terminals(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        thread
            .update(cx, |thread, cx| {
                thread.upsert_wire_tool_call(
                    acp_v2::ToolCallUpdate::new("terminal-permission")
                        .title("Run command")
                        .kind(acp_v2::ToolKind::Execute)
                        .content(vec![
                            acp_v2::ToolCallContent::Terminal(acp_v2::Terminal::new("first")),
                            acp_v2::ToolCallContent::Terminal(acp_v2::Terminal::new("second")),
                        ]),
                    cx,
                )
            })
            .expect("reported terminals");
        let request = generic_permission_prompt(
            &thread,
            Some(serde_json::json!({
                "type": "tool_call", "toolCall": {"toolCallId": "terminal-permission"}
            })),
            cx,
        );
        let (request_id, response) = request_test_generic_permission(&thread, request, cx);
        cx.run_until_parked();
        assert!(cx.debug_bounds("standalone-generic-permissions").is_none());
        click_generic_permission(request_id, Some("always"), cx);
        assert_eq!(
            response.await,
            acp_v2::RequestPermissionOutcome::Selected(acp_v2::SelectedPermissionOutcome::new(
                "always"
            ))
        );
    }

    #[gpui::test]
    async fn v2_permission_description_click_does_not_answer_request(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation.clone(), true, cx);
        let thread = active_thread(&conversation, cx).read_with(cx, |view, _| view.thread.clone());
        let source = "**[Read details](https://example.org)**";
        let request = generic_permission_prompt(&thread, None, cx).description(source);
        let (id, mut response) = request_test_generic_permission(&thread, request, cx);
        cx.run_until_parked();
        let text = cx
            .debug_bounds("generic-permission-description-**[Read details](https://example.org)**")
            .expect("permission description");
        cx.simulate_click(
            gpui::point(text.left() + px(5.), text.center().y),
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        assert!(cx.opened_url().is_none());
        assert!((&mut response).now_or_never().is_none());
        click_generic_permission(id, Some("reject"), cx);
        assert_eq!(
            response.await,
            acp_v2::RequestPermissionOutcome::Selected(acp_v2::SelectedPermissionOutcome::new(
                "reject"
            ))
        );
    }

    #[gpui::test]
    async fn test_generic_permissions_render_without_transcript_anchors(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        for (subject, selector) in [
            (
                Some(serde_json::json!({
                    "type": "command", "command": "echo **literal**", "cwd": "/tmp"
                })),
                Some("generic-permission-command-echo **literal**"),
            ),
            (None, None),
            (
                Some(serde_json::json!({
                    "type": "_future_subject",
                    "command": "not a command subject",
                    "nested": {"approval": true}
                })),
                Some("generic-permission-unknown-_future_subject"),
            ),
        ] {
            let request = generic_permission_prompt(&thread, subject, cx);
            let (request_id, response) =
                request_test_generic_permission(&thread, request.clone(), cx);
            cx.run_until_parked();
            assert!(
                cx.debug_bounds("generic-permission-title-**Permission title**")
                    .is_some()
            );
            assert!(
                cx.debug_bounds("generic-permission-description-`Permission description`")
                    .is_some()
            );
            if let Some(selector) = selector {
                assert!(cx.debug_bounds(selector).is_some());
            }
            assert!(
                cx.debug_bounds("generic-permission-command-not a command subject")
                    .is_none()
            );
            thread_view.update_in(cx, |view, window, cx| {
                assert!(
                    view.render_main_agent_awaiting_permission(window, cx)
                        .is_none()
                );
            });
            for option in &request.options {
                let selector: &'static str = Box::leak(
                    format!(
                        "generic-permission-option-{request_id:?}-{}",
                        option.option_id
                    )
                    .into_boxed_str(),
                );
                assert!(
                    cx.debug_bounds(selector).is_some(),
                    "every offered option, including unknown kinds, must be selectable"
                );
            }
            thread.read_with(cx, |thread, _| {
                assert!(thread.entries().is_empty());
                assert_eq!(
                    thread
                        .permission_request(request_id)
                        .and_then(PermissionRequest::generic_request),
                    Some(&request)
                );
            });
            click_generic_permission(request_id, None, cx);
            assert_eq!(
                response.await,
                acp_v2::RequestPermissionOutcome::Cancelled(Default::default())
            );
            assert!(
                cx.debug_bounds("generic-permission-title-**Permission title**")
                    .is_none()
            );
        }
    }

    struct CapturedGenericPermissionCards {
        thread_view: Entity<ThreadView>,
        requests: Vec<(PermissionRequestId, acp_v2::RequestPermissionRequest)>,
    }

    impl Render for CapturedGenericPermissionCards {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .w(px(300.0))
                .children(self.requests.iter().map(|(request_id, request)| {
                    self.thread_view.update(cx, |view, cx| {
                        view.render_generic_permission_card(
                            view.session_id.clone(),
                            *request_id,
                            request,
                            None,
                            cx,
                        )
                    })
                }))
        }
    }

    #[gpui::test]
    async fn test_generic_permission_long_choices_fit_narrow_card(cx: &mut TestAppContext) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let mut request = generic_permission_prompt(&thread, None, cx).description(None);
        request.options = [
            ("once", acp_v2::PermissionOptionKind::AllowOnce),
            ("permanently", acp_v2::PermissionOptionKind::AllowAlways),
        ]
        .into_iter()
        .map(|(suffix, kind)| {
            acp_v2::PermissionOption::new(
                suffix,
                format!(
                    "Apply this permission to commands in /a/very/long/project/path — {suffix}"
                ),
                kind,
            )
        })
        .collect();
        let (request_id, response) = request_test_generic_permission(&thread, request.clone(), cx);
        let original_root = cx.update(|window, _| {
            window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("workspace root")
        });
        cx.replace_root_view(|_, _| CapturedGenericPermissionCards {
            thread_view: thread_view.clone(),
            requests: vec![(request_id, request)],
        });
        cx.run_until_parked();
        let card_selector: &'static str =
            Box::leak(format!("generic-permission-{request_id:?}").into_boxed_str());
        let card = cx
            .debug_bounds(card_selector)
            .expect("narrow permission card");
        assert_eq!(card.size.width, px(300.0));
        for option_id in ["once", "permanently"] {
            let selector: &'static str = Box::leak(
                format!("generic-permission-option-{request_id:?}-{option_id}").into_boxed_str(),
            );
            let option = cx.debug_bounds(selector).expect("long-label choice");
            assert!(
                option.left() >= card.left() && option.right() <= card.right(),
                "{option_id}: {option:?} exceeds {card:?}"
            );
        }
        click_generic_permission(request_id, Some("permanently"), cx);
        assert_eq!(
            response.await,
            acp_v2::RequestPermissionOutcome::Selected(acp_v2::SelectedPermissionOutcome::new(
                "permanently"
            ))
        );
        drop(original_root);
    }

    #[gpui::test]
    async fn test_generic_permission_clicks_target_records_and_ignore_stale_cards(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let thread = thread_view.read_with(cx, |view, _| view.thread.clone());
        let request = generic_permission_prompt(
            &thread,
            Some(serde_json::json!({
                "type": "command", "command": "echo identical", "cwd": "/tmp"
            })),
            cx,
        )
        .description(None);
        let (first_id, first_response) =
            request_test_generic_permission(&thread, request.clone(), cx);
        let (second_id, second_response) =
            request_test_generic_permission(&thread, request.clone(), cx);
        cx.run_until_parked();
        let first_selector: &'static str =
            Box::leak(format!("generic-permission-option-{first_id:?}-once").into_boxed_str());
        let second_selector: &'static str =
            Box::leak(format!("generic-permission-option-{second_id:?}-once").into_boxed_str());
        let first = cx
            .debug_bounds(first_selector)
            .expect("first same-subject request");
        let second = cx
            .debug_bounds(second_selector)
            .expect("second same-subject request");
        assert!(first.top() < second.top());
        click_generic_permission(second_id, Some("custom"), cx);
        let acp_v2::RequestPermissionOutcome::Selected(outcome) = second_response.await else {
            panic!("explicit unknown-kind option must return a selection");
        };
        assert_eq!(outcome.option_id, acp_v2::PermissionOptionId::new("custom"));
        assert!(thread.read_with(cx, |thread, _| {
            thread.permission_request(first_id).is_some()
        }));
        click_generic_permission(first_id, Some("once"), cx);
        let acp_v2::RequestPermissionOutcome::Selected(outcome) = first_response.await else {
            panic!("explicit known-kind option must return a selection");
        };
        assert_eq!(outcome.option_id, acp_v2::PermissionOptionId::new("once"));

        let (third_id, third_response) =
            request_test_generic_permission(&thread, request.clone(), cx);
        // Keep a resolved request snapshot rendered so stale controls cannot
        // target a successor with the same subject or offered option IDs.
        let original_root = cx.update(|window, _| {
            window
                .root::<MultiWorkspace>()
                .flatten()
                .expect("workspace root")
        });
        cx.replace_root_view(|_, _| CapturedGenericPermissionCards {
            thread_view: thread_view.clone(),
            requests: vec![(second_id, request.clone()), (third_id, request)],
        });
        cx.run_until_parked();
        click_generic_permission(second_id, Some("once"), cx);
        click_generic_permission(second_id, None, cx);
        thread.read_with(cx, |thread, _| {
            assert!(thread.permission_request(third_id).is_some());
            assert!(thread.entries().is_empty());
        });
        click_generic_permission(third_id, None, cx);
        assert_eq!(
            third_response.await,
            acp_v2::RequestPermissionOutcome::Cancelled(Default::default())
        );
        drop(original_root);
    }

    #[gpui::test]
    async fn test_legacy_permission_shortcuts_do_not_skip_generic_requests(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let thread_view = active_thread(&conversation_view, cx);
        let (thread, conversation) = thread_view.read_with(cx, |view, _| {
            (view.thread.clone(), view.conversation.clone())
        });
        let session_id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let request = generic_permission_prompt(&thread, None, cx);
        let (generic_id, generic_response) = request_test_generic_permission(&thread, request, cx);
        let options = ToolPermissionContext::new(TerminalTool::NAME, vec!["cargo build".into()])
            .build_permission_options();
        let (legacy_id, legacy_response) =
            request_test_tool_authorization_with_options(&thread, "legacy", options, cx);
        cx.run_until_parked();
        cx.focus(&thread_view);
        cx.dispatch_action(crate::AllowOnce);
        cx.dispatch_action(crate::AllowAlways);
        cx.dispatch_action(crate::RejectOnce);
        cx.dispatch_action(crate::SelectPermissionGranularity {
            tool_call_id: "".into(),
            request_id: Some(generic_id),
            session_id: Some(session_id.0.to_string()),
            index: 0,
        });
        cx.dispatch_action(crate::ToggleCommandPattern {
            tool_call_id: "".into(),
            request_id: Some(generic_id),
            session_id: Some(session_id.0.to_string()),
            pattern_index: 0,
        });
        conversation.update(cx, |conversation, cx| {
            conversation.set_permission_choice(&session_id, generic_id, 0, cx);
            conversation.toggle_permission_pattern(&session_id, generic_id, 0, cx);
        });
        cx.run_until_parked();
        thread.read_with(cx, |thread, _| {
            assert!(thread.permission_request(generic_id).is_some());
            assert!(thread.permission_request(legacy_id).is_some());
        });
        conversation.read_with(cx, |conversation, _| {
            assert!(!conversation.permission_selections.contains_key(&generic_id));
        });
        conversation.read_with(cx, |conversation, cx| {
            assert_eq!(
                conversation.pending_tool_call_count_for_session(&session_id, cx),
                1
            );
        });
        let legacy_selector: &'static str =
            Box::leak(format!("PERMISSION_BUTTONS-{session_id}-Only this time").into_boxed_str());
        assert!(cx.debug_bounds(legacy_selector).is_some());
        click_generic_permission(generic_id, None, cx);
        assert_eq!(
            generic_response.await,
            acp_v2::RequestPermissionOutcome::Cancelled(Default::default())
        );
        cx.focus(&thread_view);
        cx.dispatch_action(crate::AllowOnce);
        cx.run_until_parked();
        assert!(matches!(
            legacy_response.await,
            acp_thread::RequestPermissionOutcome::Selected(_)
        ));
    }

    #[gpui::test]
    async fn test_generic_subagent_permissions_are_visible_and_session_scoped(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let root_view = active_thread(&conversation_view, cx);
        let (root, conversation) = root_view.read_with(cx, |view, _| {
            (view.thread.clone(), view.conversation.clone())
        });
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let child_session_id = acp_v2::SessionId::new("generic-child");
        let child_view = conversation_view.update_in(cx, |view, window, cx| {
            let child = create_test_acp_thread(
                Some(root_session_id.clone()),
                child_session_id.0.as_ref(),
                Rc::new(StubAgentConnection::new()),
                view.project.clone(),
                cx,
            );
            conversation.update(cx, |conversation, cx| {
                conversation.register_thread(child.clone(), cx);
            });
            let child_view =
                view.new_thread_view(child, conversation.clone(), false, None, window, cx);
            view.as_connected_mut()
                .expect("connected")
                .threads
                .insert(child_session_id.clone(), child_view.clone());
            child_view
        });
        let child = child_view.read_with(cx, |view, _| view.thread.clone());
        let root_request = generic_permission_prompt(&root, None, cx).description(None);
        let child_request = generic_permission_prompt(&child, None, cx).description(None);
        let (root_id, root_response) = request_test_generic_permission(&root, root_request, cx);
        let (child_id, child_response) =
            request_test_generic_permission(&child, child_request.clone(), cx);
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("generic-permission-source-generic-child")
                .is_some()
        );
        root.read_with(cx, |thread, _| assert!(thread.entries().is_empty()));
        click_generic_permission(child_id, Some("custom"), cx);
        let acp_v2::RequestPermissionOutcome::Selected(outcome) = child_response.await else {
            panic!("root must render functional child controls without a spawning tool anchor");
        };
        assert_eq!(outcome.option_id, acp_v2::PermissionOptionId::new("custom"));
        assert!(root.read_with(cx, |thread, _| thread.permission_request(root_id).is_some()));

        upsert_permission_test_tool(&root, "shared-permission-tool", cx);
        upsert_permission_test_tool(&child, "shared-permission-tool", cx);
        let child_request = generic_permission_prompt(
            &child,
            Some(serde_json::json!({
                "type": "tool_call", "toolCall": {"toolCallId": "shared-permission-tool"}
            })),
            cx,
        )
        .description(None);
        let (child_id, child_response) = request_test_generic_permission(&child, child_request, cx);
        root.update(cx, |thread, cx| {
            let spawn = acp_v1::ToolCall::new("spawn-child", "Running child")
                .name("spawn_agent")
                .status(acp_v1::ToolCallStatus::InProgress)
                .meta(acp_v1::Meta::from_iter([(
                    acp_thread::SUBAGENT_SESSION_INFO_META_KEY.into(),
                    serde_json::to_value(acp_thread::SubagentSessionInfo {
                        session_id: child_session_id.clone(),
                        message_start_index: 0,
                        message_end_index: None,
                    })
                    .expect("subagent session context"),
                )]));
            thread.upsert_tool_call(spawn, cx).expect("spawning tool");
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("generic-permission-source-generic-child")
                .is_some()
        );
        conversation.read_with(cx, |conversation, cx| {
            assert_eq!(
                conversation.pending_tool_call_count_for_session(&child_session_id, cx),
                0
            );
            assert!(conversation.subagents_awaiting_permission(cx).is_empty());
        });
        conversation_view.update_in(cx, |view, window, cx| {
            view.navigate_to_thread(child_session_id, window, cx);
        });
        cx.run_until_parked();
        let root_selector: &'static str =
            Box::leak(format!("generic-permission-cancel-{root_id:?}").into_boxed_str());
        assert!(cx.debug_bounds(root_selector).is_none());
        assert!(cx.debug_bounds("standalone-generic-permissions").is_none());
        let child_card = cx
            .debug_bounds("tool-call-shared-permission-tool-standalone")
            .expect("child tool card");
        let child_selector =
            Box::leak(format!("generic-permission-cancel-{child_id:?}").into_boxed_str());
        let child_control = cx.debug_bounds(child_selector).expect("child control");
        assert!(
            child_control.top() >= child_card.top()
                && child_control.bottom() <= child_card.bottom()
        );
        click_generic_permission(child_id, None, cx);
        assert_eq!(
            child_response.await,
            acp_v2::RequestPermissionOutcome::Cancelled(Default::default())
        );
        assert!(root.read_with(cx, |thread, _| thread.permission_request(root_id).is_some()));
        conversation_view.update_in(cx, |view, window, cx| {
            view.navigate_to_thread(root_session_id, window, cx);
        });
        cx.run_until_parked();
        click_generic_permission(root_id, None, cx);
        assert_eq!(
            root_response.await,
            acp_v2::RequestPermissionOutcome::Cancelled(Default::default())
        );
    }

    #[gpui::test]
    async fn test_generic_permissions_pending_before_registration_render_without_another_event(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let root_view = active_thread(&conversation_view, cx);
        let (root, conversation) = root_view.read_with(cx, |view, _| {
            (view.thread.clone(), view.conversation.clone())
        });
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let project = conversation_view.read_with(cx, |view, _| view.project.clone());
        cx.run_until_parked();

        for queued_event in [false, true] {
            let child_session_id = acp_v2::SessionId::new(if queued_event {
                "queued-generic-child"
            } else {
                "late-generic-child"
            });
            let child = cx.update(|_, cx| {
                create_test_acp_thread(
                    Some(root_session_id.clone()),
                    child_session_id.0.as_ref(),
                    Rc::new(StubAgentConnection::new()),
                    project.clone(),
                    cx,
                )
            });
            let request = generic_permission_prompt(&child, None, cx).description(None);
            let (request_id, response) = if queued_event {
                cx.update(|_, cx| {
                    let pending = child.update(cx, |thread, cx| {
                        thread
                            .request_permission(request, cx)
                            .expect("queued request")
                    });
                    conversation.update(cx, |conversation, cx| {
                        conversation.register_thread(child.clone(), cx);
                    });
                    pending
                })
            } else {
                let pending = request_test_generic_permission(&child, request, cx);
                cx.run_until_parked();
                conversation.update(cx, |conversation, cx| {
                    conversation.register_thread(child.clone(), cx);
                });
                pending
            };
            conversation.read_with(cx, |conversation, _| {
                assert_eq!(
                    conversation.permission_requests.get(&child_session_id),
                    Some(&vec![request_id])
                );
            });
            cx.run_until_parked();
            let selector: &'static str =
                Box::leak(format!("generic-permission-cancel-{request_id:?}").into_boxed_str());
            assert!(
                cx.debug_bounds(selector).is_some(),
                "hydrated requests must render without focus, navigation, or another thread event"
            );
            conversation.read_with(cx, |conversation, _| {
                assert_eq!(
                    conversation.permission_requests.get(&child_session_id),
                    Some(&vec![request_id]),
                    "queued request events must not duplicate hydrated state"
                );
            });
            click_generic_permission(request_id, Some("custom"), cx);
            assert_eq!(
                response.await,
                acp_v2::RequestPermissionOutcome::Selected(acp_v2::SelectedPermissionOutcome::new(
                    "custom"
                ))
            );
            assert!(cx.debug_bounds(selector).is_none());
            child.read_with(cx, |thread, _| {
                assert!(thread.entries().is_empty());
                assert_eq!(thread.pending_permission_requests().count(), 0);
            });
            let request = generic_permission_prompt(&child, None, cx).description(None);
            let (later_id, later_response) = request_test_generic_permission(&child, request, cx);
            cx.run_until_parked();
            click_generic_permission(later_id, None, cx);
            assert_eq!(
                later_response.await,
                acp_v2::RequestPermissionOutcome::Cancelled(Default::default())
            );
        }
        root.read_with(cx, |thread, _| assert!(thread.entries().is_empty()));
    }

    /// Set up a `ConversationView` whose active thread has a single tool call
    /// awaiting permission. Returns the conversation view, its active
    /// `ThreadView`, and the entry index of the tool call within the thread.
    async fn setup_pending_permission_thread<'a>(
        tool_call_id: &str,
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<ConversationView>,
        Entity<ThreadView>,
        usize,
        &'a mut VisualTestContext,
    ) {
        let tool_call_id_value = acp_v2::ToolCallId::new(tool_call_id);
        let tool_call = acp_v1::ToolCall::new(
            acp_v1::ToolCallId::new(tool_call_id_value.0.clone()),
            "Run something",
        )
        .kind(acp_v1::ToolKind::Edit);

        let connection =
            StubAgentConnection::new().with_permission_requests(HashMap::from_iter([(
                tool_call_id_value.clone(),
                PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
                    "allow",
                    "Allow",
                    acp_v2::PermissionOptionKind::AllowOnce,
                )]),
            )]));
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::ToolCall(tool_call)]);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        cx.update(|_window, cx| {
            AgentSettings::override_global(
                AgentSettings {
                    notify_when_agent_waiting: NotifyWhenAgentWaiting::Never,
                    ..AgentSettings::get_global(cx).clone()
                },
                cx,
            );
        });

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });

        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));

        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        let entry_ix = thread_view.read_with(cx, |view, cx| {
            view.thread
                .read(cx)
                .entries()
                .iter()
                .position(|entry| {
                    matches!(
                        entry,
                        acp_thread::AgentThreadEntry::ToolCall(call)
                            if call.id == tool_call_id_value
                    )
                })
                .expect("tool call entry should exist after run_until_parked")
        });

        (conversation_view, thread_view, entry_ix, cx)
    }

    struct TestListView {
        list_state: ListState,
    }

    impl Render for TestListView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            list(self.list_state.clone(), |_, _, _| {
                div().h(px(20.0)).w_full().into_any_element()
            })
            .size_full()
        }
    }

    fn draw_thread_list_at(
        thread_view: &Entity<ThreadView>,
        scroll_top: ListOffset,
        cx: &mut VisualTestContext,
    ) {
        let list_state = thread_view.read_with(cx, |view, _cx| view.list_state.clone());
        list_state.scroll_to(scroll_top);
        cx.draw(
            point(px(0.0), px(0.0)),
            size(px(100.0), px(20.0)),
            |_, cx| {
                cx.new(|_| TestListView {
                    list_state: list_state.clone(),
                })
                .into_any_element()
            },
        );
    }

    #[gpui::test]
    async fn test_permission_row_hidden_when_inline_bounds_unavailable(cx: &mut TestAppContext) {
        init_test(cx);

        let (_view, thread_view, entry_ix, cx) =
            setup_pending_permission_thread("perm-no-bounds", cx).await;

        // Pin the scroll top to the entry so it isn't treated as above the
        // viewport, forcing the unmeasured-bounds path we want to exercise.
        thread_view.read_with(cx, |view, _cx| {
            view.list_state.scroll_to(ListOffset {
                item_ix: entry_ix,
                offset_in_item: px(0.0),
            });
        });
        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_none(),
                "Floating row should stay hidden until the inline prompt has known list bounds"
            );
        });
    }

    #[gpui::test]
    async fn test_pending_tool_call_for_session_scopes_to_that_session(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());

        let session_id_a = acp_v2::SessionId::new("thread-a");
        let session_id_b = acp_v2::SessionId::new("thread-b");
        let (thread_a, thread_b, conversation) = cx.update(|cx| {
            let thread_a =
                create_test_acp_thread(None, "thread-a", connection.clone(), project.clone(), cx);
            let thread_b =
                create_test_acp_thread(None, "thread-b", connection.clone(), project.clone(), cx);
            let conversation = cx.new(|cx| {
                let mut conversation = Conversation::default();
                conversation.register_thread(thread_a.clone(), cx);
                conversation.register_thread(thread_b.clone(), cx);
                conversation
            });
            (thread_a, thread_b, conversation)
        });

        // Pending tool calls in both threads. Unlike `pending_tool_call`,
        // `pending_tool_call_for_session` must not fall back across threads.
        let _task_a = request_test_tool_authorization(&thread_a, "tc-a", "allow-a", cx);
        let _task_b = request_test_tool_authorization(&thread_b, "tc-b", "allow-b", cx);

        cx.read(|cx| {
            let tool_call_id_a = conversation
                .read(cx)
                .pending_tool_call_for_session(&session_id_a, cx)
                .expect("Expected a pending tool call in thread A");
            assert_eq!(tool_call_id_a, acp_v2::ToolCallId::new("tc-a"));

            let tool_call_id_b = conversation
                .read(cx)
                .pending_tool_call_for_session(&session_id_b, cx)
                .expect("Expected a pending tool call in thread B");
            assert_eq!(tool_call_id_b, acp_v2::ToolCallId::new("tc-b"));
        });
    }

    #[gpui::test]
    async fn test_permission_row_scroll_to_dismisses_row(cx: &mut TestAppContext) {
        init_test(cx);

        let (_view, thread_view, entry_ix, cx) =
            setup_pending_permission_thread("perm-scroll", cx).await;

        // Start off-screen below the viewport. The row is visible because the
        // item has bounds that do not intersect the viewport.
        draw_thread_list_at(
            &thread_view,
            ListOffset {
                item_ix: 0,
                offset_in_item: px(0.0),
            },
            cx,
        );
        thread_view.read_with(cx, |view, _cx| {
            assert!(
                view.list_state.bounds_for_item(entry_ix).is_some(),
                "The tool call entry must be measured for this test to exercise the\
                 \"entry below viewport\" branch. If list overdraw stops measuring\
                 offscreen items, this test needs to drive measurement another way."
            );
        });
        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_some()
            );
        });

        // Simulate clicking "Scroll to": the list scrolls to the entry and the
        // measured item bounds intersect the viewport.
        draw_thread_list_at(
            &thread_view,
            ListOffset {
                item_ix: entry_ix,
                offset_in_item: px(0.0),
            },
            cx,
        );

        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_none(),
                "Floating row should disappear after scrolling brings the inline prompt into view"
            );
        });
    }

    #[gpui::test]
    async fn test_permission_row_does_not_flicker_when_activity_bar_squeezes_list(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (_view, thread_view, _entry_ix, cx) =
            setup_pending_permission_thread("perm-flicker", cx).await;

        // Give the pending tool call tall content (like a full plan awaiting
        // approval), so the floating row embedding it dwarfs the panel.
        let thread = thread_view.read_with(cx, |view, _cx| view.thread.clone());
        thread.update(cx, |thread, cx| {
            thread
                .handle_session_update(
                    acp_v1::SessionUpdate::ToolCallUpdate(acp_v1::ToolCallUpdate::new(
                        acp_v1::ToolCallId::new("perm-flicker"),
                        acp_v1::ToolCallUpdateFields::new().content(vec![
                            acp_v1::ToolCallContent::Content(acp_v1::Content::new(
                                acp_v1::ContentBlock::Text(acp_v1::TextContent::new(
                                    "Plan step\n\n".repeat(100),
                                )),
                            )),
                        ]),
                    )),
                    cx,
                )
                .expect("tool call content update should be accepted");
        });
        cx.run_until_parked();

        // Park the inline prompt below the viewport so the floating row renders.
        thread_view.read_with(cx, |view, _cx| {
            view.list_state.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.0),
            });
        });

        // Drive several real window draws. Each draw lays out the activity bar
        // (containing the floating row) and the conversation list together, so
        // the row's height feeds back into the list viewport height that the
        // next frame's visibility decision is based on. Since showing the row
        // squeezes the list to zero height, a decision that treats a
        // zero-height viewport as "unknown" makes the row's visibility
        // oscillate from frame to frame, flickering between the conversation
        // and the permission prompt.
        let mut row_visibility = Vec::new();
        for _ in 0..4 {
            thread_view.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
            thread_view.update_in(cx, |view, window, cx| {
                row_visibility.push(
                    view.render_main_agent_awaiting_permission(window, cx)
                        .is_some(),
                );
            });
        }
        assert_eq!(
            row_visibility,
            vec![true; 4],
            "Floating row visibility must be stable across frames (false entries mean flicker)"
        );
    }

    #[gpui::test]
    async fn test_permission_row_shown_when_inline_prompt_is_above_viewport(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (_view, thread_view, entry_ix, cx) =
            setup_pending_permission_thread("perm-above", cx).await;

        let thread = thread_view.read_with(cx, |view, _cx| view.thread.clone());
        thread.update(cx, |thread, cx| {
            let result = thread.handle_session_update(
                acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                    "More content".into(),
                )),
                cx,
            );
            assert!(
                result.is_ok(),
                "following assistant message should be accepted"
            );
        });

        draw_thread_list_at(
            &thread_view,
            ListOffset {
                item_ix: entry_ix + 1,
                offset_in_item: px(0.0),
            },
            cx,
        );
        thread_view.read_with(cx, |view, _cx| {
            assert!(
                entry_ix < view.list_state.logical_scroll_top().item_ix,
                "The tool call entry should be above the logical scroll top"
            );
        });
        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_some(),
                "Floating row should be visible when the inline prompt is above the viewport"
            );
        });

        // Scrolling up to the entry brings it back into view.
        draw_thread_list_at(
            &thread_view,
            ListOffset {
                item_ix: entry_ix,
                offset_in_item: px(0.0),
            },
            cx,
        );
        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_none(),
                "Floating row should disappear after scrolling brings the inline prompt into view"
            );
        });
    }

    #[gpui::test]
    async fn test_permission_row_disappears_when_authorized(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, thread_view, _entry_ix, cx) =
            setup_pending_permission_thread("perm-allow", cx).await;

        // Park the inline prompt below the viewport so the floating row would render.
        draw_thread_list_at(
            &thread_view,
            ListOffset {
                item_ix: 0,
                offset_in_item: px(0.0),
            },
            cx,
        );
        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_some(),
                "Floating row should be visible before authorizing"
            );
        });

        // Dispatch the same AuthorizeToolCall action the row's Allow button
        // wires up.
        conversation_view.update_in(cx, |_, window, cx| {
            window.dispatch_action(
                crate::AuthorizeToolCall {
                    tool_call_id: "perm-allow".to_string(),
                    request_id: None,
                    session_id: None,
                    option_id: "allow".to_string(),
                    option_kind: "AllowOnce".to_string(),
                }
                .boxed_clone(),
                cx,
            );
        });
        cx.run_until_parked();

        conversation_view.read_with(cx, |view, cx| {
            assert!(
                view.pending_tool_call(cx).is_none(),
                "Tool call should no longer be pending after Allow is clicked"
            );
        });
        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_none(),
                "Floating row should disappear once the permission is granted"
            );
        });
    }

    #[gpui::test]
    async fn test_permission_row_ignores_subagent_requests(cx: &mut TestAppContext) {
        init_test(cx);

        // Build a baseline ConversationView with no permission requests, so we
        // have a real `ThreadView` to call `render_main_agent_awaiting_permission` on.
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        let message_editor = message_editor(&conversation_view, cx);
        message_editor.update_in(cx, |editor, window, cx| {
            editor.set_text("Hello", window, cx);
        });
        active_thread(&conversation_view, cx)
            .update_in(cx, |view, window, cx| view.send(window, cx));
        cx.run_until_parked();

        let thread_view = active_thread(&conversation_view, cx);
        let parent_session_id =
            thread_view.read_with(cx, |view, cx| view.thread.read(cx).session_id().clone());
        let conversation = thread_view.read_with(cx, |view, _cx| view.conversation.clone());

        // Attach a subagent thread with a pending tool-call permission request.
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let stub: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());
        let subagent_thread = cx.update(|_window, cx| {
            create_test_acp_thread(
                Some(parent_session_id.clone()),
                "subagent",
                stub,
                project,
                cx,
            )
        });
        conversation.update(cx, |conversation, cx| {
            conversation.register_thread(subagent_thread.clone(), cx);
        });
        let _subagent_task =
            request_test_tool_authorization(&subagent_thread, "sub-tc", "allow-sub", cx);
        cx.run_until_parked();

        cx.read(|cx| {
            assert!(
                conversation
                    .read(cx)
                    .pending_tool_call_for_session(&parent_session_id, cx)
                    .is_none(),
                "Subagent requests must not surface as pending in the parent session"
            );
            assert!(
                !conversation
                    .read(cx)
                    .subagents_awaiting_permission(cx)
                    .is_empty(),
                "Subagent permission row should still see the pending request"
            );
        });

        thread_view.update_in(cx, |view, window, cx| {
            assert!(
                view.render_main_agent_awaiting_permission(window, cx)
                    .is_none(),
                "Subagent permission requests should not trigger the main-agent floating row"
            );
        });
    }

    #[gpui::test]
    async fn test_move_queued_message_to_empty_main_editor(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;

        // Add a plain-text message to the queue directly.
        active_thread(&conversation_view, cx).update_in(cx, |thread, window, cx| {
            thread.add_to_queue(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "queued message".to_string(),
                ))],
                vec![],
                window,
                cx,
            );
            // Main editor must be empty for this path — it is by default, but
            // assert to make the precondition explicit.
            assert!(thread.message_editor.read(cx).is_empty(cx));
            let id = thread.message_queue.first_id().unwrap();
            thread.move_queued_message_to_main_editor(id, None, None, window, cx);
        });

        cx.run_until_parked();

        // Queue should now be empty.
        let queue_len = active_thread(&conversation_view, cx)
            .read_with(cx, |thread, _cx| thread.message_queue.len());
        assert_eq!(queue_len, 0, "Queue should be empty after move");

        // Main editor should contain the queued message text.
        let text = message_editor(&conversation_view, cx).update(cx, |editor, cx| editor.text(cx));
        assert_eq!(
            text, "queued message",
            "Main editor should contain the moved queued message"
        );
    }

    #[gpui::test]
    async fn test_move_queued_message_to_non_empty_main_editor(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;

        // Seed the main editor with existing content.
        message_editor(&conversation_view, cx).update_in(cx, |editor, window, cx| {
            editor.set_message(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "existing content".to_string(),
                ))],
                window,
                cx,
            );
        });

        // Add a plain-text message to the queue.
        active_thread(&conversation_view, cx).update_in(cx, |thread, window, cx| {
            thread.add_to_queue(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "queued message".to_string(),
                ))],
                vec![],
                window,
                cx,
            );
            let id = thread.message_queue.first_id().unwrap();
            thread.move_queued_message_to_main_editor(id, None, None, window, cx);
        });

        cx.run_until_parked();

        // Queue should now be empty.
        let queue_len = active_thread(&conversation_view, cx)
            .read_with(cx, |thread, _cx| thread.message_queue.len());
        assert_eq!(queue_len, 0, "Queue should be empty after move");

        // Main editor should contain existing content + separator + queued content.
        let text = message_editor(&conversation_view, cx).update(cx, |editor, cx| editor.text(cx));
        assert_eq!(
            text, "existing content\n\nqueued message",
            "Main editor should have existing content and queued message separated by two newlines"
        );
    }

    #[gpui::test]
    async fn test_move_up_in_empty_editor_restores_last_queued_message(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        active_thread(&conversation_view, cx).update_in(cx, |thread, window, cx| {
            thread.add_to_queue(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "first queued".to_string(),
                ))],
                vec![],
                window,
                cx,
            );
            thread.add_to_queue(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "second queued".to_string(),
                ))],
                vec![],
                window,
                cx,
            );
        });
        cx.run_until_parked();

        let editor = message_editor(&conversation_view, cx);
        cx.focus(&editor);

        editor.update_in(cx, |_editor, window, cx| {
            window.dispatch_action(Box::new(zed_actions::editor::MoveUp), cx);
        });
        cx.run_until_parked();

        let queue_len = active_thread(&conversation_view, cx)
            .read_with(cx, |thread, _cx| thread.message_queue.len());
        assert_eq!(
            queue_len, 1,
            "Up arrow should pull the last queued message out of the queue"
        );
        let text = editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(
            text, "second queued",
            "Main editor should contain the last queued message"
        );

        // With a non-empty editor, another MoveUp must not consume the queue.
        editor.update_in(cx, |_editor, window, cx| {
            window.dispatch_action(Box::new(zed_actions::editor::MoveUp), cx);
        });
        cx.run_until_parked();

        let queue_len = active_thread(&conversation_view, cx)
            .read_with(cx, |thread, _cx| thread.message_queue.len());
        assert_eq!(queue_len, 1, "Queue should be untouched");
        let text = editor.update(cx, |editor, cx| editor.text(cx));
        assert_eq!(text, "second queued");
    }

    #[gpui::test]
    async fn test_paste_text_into_queued_message_promotes_to_main_editor(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) = paste_into_queued_message(
            cx,
            ClipboardItem::new_string("PASTED".to_string()),
            watch::Receiver::constant(
                acp_v2::PromptCapabilities::new().image(acp_v2::PromptImageCapabilities::new()),
            ),
        )
        .await;

        let queue_len = active_thread(&conversation_view, cx)
            .read_with(cx, |thread, _cx| thread.message_queue.len());
        assert_eq!(queue_len, 0);

        let text = message_editor(&conversation_view, cx).update(cx, |editor, cx| editor.text(cx));
        assert_eq!(text, "queued PASTEDmessage");
    }

    #[gpui::test]
    async fn test_paste_image_into_queued_message_promotes_to_main_editor(cx: &mut TestAppContext) {
        init_test(cx);

        use base64::Engine as _;
        use std::io::Write as _;
        let png_bytes = base64::prelude::BASE64_STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .unwrap();
        let mut image_file = tempfile::Builder::new().suffix(".png").tempfile().unwrap();
        image_file.write_all(&png_bytes).unwrap();

        let initial_capabilities: acp_v2::PromptCapabilities = serde_json::from_value(json!({
            "image": {},
            "audio": {},
            "embeddedContext": {},
            "_meta": { "initial": ["preserved"] }
        }))
        .expect("valid advertised prompt capabilities");
        let (mut capabilities_sender, capabilities_receiver) =
            watch::channel(initial_capabilities.clone());
        let image_clipboard = ClipboardItem {
            entries: vec![gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                vec![image_file.path().to_path_buf()].into(),
            ))],
        };
        let (conversation_view, cx) =
            paste_into_queued_message(cx, image_clipboard.clone(), capabilities_receiver).await;

        let queue_len = active_thread(&conversation_view, cx)
            .read_with(cx, |thread, _cx| thread.message_queue.len());
        assert_eq!(queue_len, 0);

        let text = message_editor(&conversation_view, cx).update(cx, |editor, cx| editor.text(cx));
        let image_name = image_file.path().file_name().unwrap().to_string_lossy();
        let expected_uri = acp_thread::MentionUri::PastedImage {
            name: image_name.to_string(),
        }
        .to_uri()
        .to_string();
        assert_eq!(
            text,
            format!("queued [@{image_name}]({expected_uri}) message"),
        );

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.read_with(cx, |view, cx| {
            let capabilities = view.session_capabilities.read();
            assert!(capabilities.supports_images());
            assert!(capabilities.supports_embedded_context());
            assert_eq!(capabilities.prompt_capabilities(), &initial_capabilities);
            assert_eq!(
                view.thread.read(cx).prompt_capabilities(),
                &initial_capabilities
            );
        });

        let replacement_payload = json!({
            "image": { "_meta": { "image": ["opaque", 1] } },
            "audio": { "_meta": { "audio": { "opaque": true } } },
            "embeddedContext": { "_meta": { "context": ["opaque", null] } },
            "_meta": { "replacement": { "opaque": [false, 2] } }
        });
        let replacement: acp_v2::PromptCapabilities =
            serde_json::from_value(replacement_payload.clone())
                .expect("valid replacement prompt capabilities");
        capabilities_sender
            .send(replacement)
            .expect("thread is observing prompt capabilities");
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            let capabilities = view.session_capabilities.read();
            assert!(capabilities.supports_images());
            assert!(capabilities.supports_embedded_context());
            assert_eq!(
                serde_json::to_value(capabilities.prompt_capabilities())
                    .expect("serialize retained prompt capabilities"),
                replacement_payload
            );
            assert_eq!(
                capabilities.prompt_capabilities(),
                view.thread.read(cx).prompt_capabilities()
            );
        });

        let disabled_capabilities: acp_v2::PromptCapabilities = serde_json::from_value(json!({
            "image": null,
            "audio": null,
            "embeddedContext": null,
            "_meta": { "disabled": ["preserved"] }
        }))
        .expect("valid unadvertised prompt capabilities");
        capabilities_sender
            .send(disabled_capabilities.clone())
            .expect("thread is still observing prompt capabilities");
        cx.run_until_parked();
        thread_view.read_with(cx, |view, cx| {
            let capabilities = view.session_capabilities.read();
            assert!(!capabilities.supports_images());
            assert!(!capabilities.supports_embedded_context());
            assert_eq!(capabilities.prompt_capabilities(), &disabled_capabilities);
            assert_eq!(
                view.thread.read(cx).prompt_capabilities(),
                &disabled_capabilities
            );
        });

        let editor = message_editor(&conversation_view, cx);
        cx.write_to_clipboard(image_clipboard);
        editor.update_in(cx, |editor, window, cx| {
            editor.clear(window, cx);
            editor.paste(&Paste, window, cx);
        });
        cx.run_until_parked();
        editor.read_with(cx, |editor, cx| {
            assert!(
                editor.is_empty(cx),
                "disabled image support must prevent paste"
            );
        });
    }

    async fn paste_into_queued_message(
        cx: &mut TestAppContext,
        clipboard: ClipboardItem,
        prompt_capabilities: watch::Receiver<acp_v2::PromptCapabilities>,
    ) -> (Entity<ConversationView>, &mut VisualTestContext) {
        let connection = StubAgentConnection::new().with_prompt_capabilities(prompt_capabilities);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection), cx).await;
        add_to_workspace(conversation_view.clone(), cx);

        active_thread(&conversation_view, cx).update_in(cx, |thread, window, cx| {
            thread.add_to_queue(
                vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                    "queued message".to_string(),
                ))],
                vec![],
                window,
                cx,
            );
        });
        conversation_view.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        let queued_editor = active_thread(&conversation_view, cx).read_with(cx, |thread, _cx| {
            thread
                .message_queue
                .first()
                .map(|entry| entry.editor.clone())
                .expect("queued message editor not created")
        });

        cx.write_to_clipboard(clipboard);

        queued_editor.update_in(cx, |message_editor, window, cx| {
            message_editor.editor().update(cx, |editor, cx| {
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                    selections.select_ranges([MultiBufferOffset(7)..MultiBufferOffset(7)]);
                });
            });
            message_editor.paste(&Paste, window, cx);
        });
        cx.run_until_parked();

        (conversation_view, cx)
    }

    #[gpui::test]
    async fn test_close_all_sessions_skips_when_unsupported(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs, [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let thread_store = cx.update(|_window, cx| cx.new(|cx| ThreadStore::new(cx)));
        let connection_store =
            cx.update(|_window, cx| cx.new(|cx| AgentConnectionStore::new(project.clone(), cx)));

        // StubAgentConnection defaults to supports_close_session() -> false
        let conversation_view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConversationView::new(
                    Rc::new(StubAgentServer::default_response()),
                    connection_store,
                    Agent::Custom { id: "Test".into() },
                    None,
                    None,
                    None,
                    None,
                    None,
                    workspace.downgrade(),
                    project,
                    Some(thread_store),
                    AgentThreadSource::AgentPanel,
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        conversation_view.read_with(cx, |view, _cx| {
            let connected = view.as_connected().expect("Should be connected");
            assert!(
                !connected.threads.is_empty(),
                "There should be at least one thread"
            );
            assert!(
                !connected.connection.supports_close_session(),
                "StubAgentConnection should not support close"
            );
        });

        conversation_view
            .update(cx, |view, cx| {
                view.as_connected()
                    .expect("Should be connected")
                    .close_all_sessions(cx)
            })
            .await
            .expect("unsupported batch close is a no-op");
    }

    #[gpui::test]
    async fn test_close_all_sessions_calls_close_when_supported(cx: &mut TestAppContext) {
        init_test(cx);

        for replace_state in [false, true] {
            let connection = CloseCapableConnection::new();
            assert!(connection.should_close_sessions_on_release());
            let calls = connection.closed_sessions.clone();
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(connection), cx).await;
            let expected = conversation_view.read_with(cx, |view, _| {
                view.as_connected().expect("connected").threads.len()
            });
            assert!(expected > 0);
            conversation_view
                .update(cx, |view, cx| {
                    view.as_connected()
                        .expect("connected")
                        .close_all_sessions(cx)
                })
                .await
                .expect("explicit close");
            assert_eq!(calls.lock().len(), expected);
            calls.lock().clear();
            if replace_state {
                conversation_view.update(cx, |view, cx| {
                    view.set_server_state(
                        ServerState::LoadError {
                            error: LoadError::Other("replacement".into()),
                        },
                        cx,
                    )
                });
            } else {
                drop(conversation_view);
            }
            cx.update(|_, _| ());
            cx.run_until_parked();
            assert_eq!(
                calls.lock().len(),
                expected,
                "default automatic cleanup is preserved"
            );
        }
    }

    fn create_test_acp_subagent(
        parent_session_id: acp_v2::SessionId,
        session_id: &str,
        connection: Rc<dyn AgentConnection>,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Entity<AcpThread> {
        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        cx.new(|cx| {
            AcpThread::new(
                Some(parent_session_id),
                None,
                None,
                connection,
                project,
                action_log,
                acp_v2::SessionId::new(session_id),
                watch::Receiver::constant(acp_v2::PromptCapabilities::new()),
                cx,
            )
            .agent_owned()
        })
    }

    #[gpui::test]
    async fn test_subagent_label_prefers_the_acp_parents_title(cx: &mut TestAppContext) {
        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let connection: Rc<dyn AgentConnection> = Rc::new(StubAgentConnection::new());
        let (native_child, acp_child) = cx.update(|cx| {
            let parent = acp_v2::SessionId::new("parent");
            (
                create_test_acp_thread(
                    Some(parent.clone()),
                    "native-child",
                    connection.clone(),
                    project.clone(),
                    cx,
                ),
                create_test_acp_subagent(parent, "acp-child", connection, project, cx),
            )
        });
        let label = |thread: &Entity<AcpThread>, cx: &mut TestAppContext| {
            thread.read_with(cx, |thread, _| thread_view::subagent_label(thread))
        };
        assert_eq!(label(&native_child, cx), "Subagent");

        for thread in [&native_child, &acp_child] {
            thread.update(cx, |thread, cx| {
                thread.update_session_info(acp_v2::SessionInfoUpdate::new().title("Own title"), cx)
            });
        }
        assert_eq!(label(&native_child, cx), "Own title");
        assert_eq!(label(&acp_child, cx), "Own title");

        acp_child.update(cx, |thread, cx| {
            thread
                .update_subagent_association(
                    &acp_v2::SubagentUpdate::new("acp-child").title("Parent title"),
                    cx,
                )
                .expect("ACP subagent")
        });
        assert_eq!(label(&acp_child, cx), "Parent title");
    }

    #[gpui::test]
    async fn test_session_message_participant_opens_its_session(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let root =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let child = conversation_view.update(cx, |view, cx| {
            create_test_acp_subagent(
                root_session_id.clone(),
                "child",
                Rc::new(connection.clone()),
                view.project.clone(),
                cx,
            )
        });
        child.update(cx, |child, cx| {
            child
                .update_subagent_association(
                    &acp_v2::SubagentUpdate::new("child").title("Investigator"),
                    cx,
                )
                .expect("ACP subagent")
        });
        // Each ACP notification is applied in its own update, as here.
        root.update(cx, |root, cx| root.register_subagent(child.clone(), cx));
        // The subagent's own view of its reply sits between entries that overflow the view.
        let long_text = vec!["Working on it"; 40].join("\n\n");
        for message_id in ["work-1", "work-2", "work-3", "reply", "work-4", "work-5"] {
            child
                .update(cx, |child, cx| {
                    if message_id == "reply" {
                        child.upsert_session_message(
                            acp_v2::SessionMessage::new("reply")
                                .sender_session_id(acp_v2::SessionId::new("child"))
                                .recipient_session_id(root_session_id.clone())
                                .content(vec!["Found it".into()]),
                            cx,
                        )
                    } else {
                        child.upsert_user_message(
                            acp_v2::UserMessage::new(message_id)
                                .content(vec![long_text.as_str().into()]),
                            cx,
                        )
                    }
                })
                .expect("subagent entry");
        }
        // An outgoing message to a subagent is its card, so this test uses its reply.
        root.update(cx, |root, cx| {
            root.upsert_session_message(
                acp_v2::SessionMessage::new("from-child")
                    .sender_session_id(acp_v2::SessionId::new("child"))
                    .recipient_session_id(root_session_id.clone())
                    .sender_message_id(acp_v2::MessageId::new("reply"))
                    .content(vec!["Found it".into()]),
                cx,
            )
        })
        .expect("incoming message");
        root.update(cx, |root, cx| {
            root.upsert_session_message(
                acp_v2::SessionMessage::new("from-unknown")
                    .sender_session_id(acp_v2::SessionId::new("unknown"))
                    .recipient_session_id(root_session_id.clone())
                    .content(vec!["Hello".into()]),
                cx,
            )
        })
        .expect("incoming message");
        cx.run_until_parked();

        active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
            for (session_id, expected) in [
                ("child", Some("Investigator")),
                (root_session_id.0.as_ref(), Some("Main Agent")),
                ("unknown", None),
            ] {
                assert_eq!(
                    view.session_participant_label(&acp_v2::SessionId::new(session_id), cx),
                    expected.map(SharedString::from),
                    "{session_id}"
                );
            }
        });
        assert!(
            cx.debug_bounds("session-message-participant-1").is_none(),
            "an unknown participant is not a link"
        );
        let link = cx
            .debug_bounds("session-message-participant-0")
            .expect("the sender links to its session");
        cx.simulate_click(link.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        let (active_session_id, scroll_top) =
            active_thread(&conversation_view, cx).read_with(cx, |view, cx| {
                (
                    view.thread.read(cx).session_id().clone(),
                    view.list_state.logical_scroll_top().item_ix,
                )
            });
        assert_eq!(active_session_id, acp_v2::SessionId::new("child"));
        assert_eq!(
            scroll_top, 3,
            "the link opens the subagent at its view of the message"
        );
    }

    #[gpui::test]
    async fn test_tool_call_session_reference_opens_its_session(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let root =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let child = conversation_view.update(cx, |view, cx| {
            create_test_acp_subagent(
                root_session_id.clone(),
                "child",
                Rc::new(connection.clone()),
                view.project.clone(),
                cx,
            )
        });
        child.update(cx, |child, cx| {
            child
                .update_subagent_association(
                    &acp_v2::SubagentUpdate::new("child").title("Investigator"),
                    cx,
                )
                .expect("ACP subagent")
        });
        root.update(cx, |root, cx| root.register_subagent(child.clone(), cx));
        root.update(cx, |root, cx| {
            root.upsert_wire_tool_call(
                acp_v2::ToolCallUpdate::new("delegate")
                    .title("Delegate")
                    .status(acp_v2::ToolCallStatus::Completed)
                    .content(vec![
                        acp_v2::SessionReference::new("child").into(),
                        acp_v2::SessionReference::new("unknown").into(),
                    ]),
                cx,
            )
        })
        .expect("tool call");
        conversation_view.update(cx, |view, cx| view.expand_tool_call("delegate".into(), cx));
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("tool-call-session-reference-0-1").is_none(),
            "an unknown session is not a link"
        );
        let link = cx
            .debug_bounds("tool-call-session-reference-0-0")
            .expect("the reference links to its session");
        cx.simulate_click(link.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        let active_session_id = active_thread(&conversation_view, cx)
            .read_with(cx, |view, cx| view.thread.read(cx).session_id().clone());
        assert_eq!(active_session_id, acp_v2::SessionId::new("child"));
    }

    #[gpui::test]
    async fn test_first_message_to_an_acp_subagent_shows_its_card(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new()
            .with_description_format(acp_thread::AgentDescriptionFormat::Markdown);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let root =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let child = conversation_view.update(cx, |view, cx| {
            create_test_acp_subagent(
                root_session_id.clone(),
                "child",
                Rc::new(connection.clone()),
                view.project.clone(),
                cx,
            )
        });
        child.update(cx, |child, cx| {
            child
                .update_subagent_association(
                    &acp_v2::SubagentUpdate::new("child").title("Investigator"),
                    cx,
                )
                .expect("ACP subagent")
        });
        child.update(cx, |child, cx| {
            child
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("reported state")
        });
        // Each ACP notification is applied in its own update, as here.
        root.update(cx, |root, cx| root.register_subagent(child.clone(), cx));
        for (message_id, text) in [
            ("launch", "Check the failure"),
            ("follow-up", "Also check Windows"),
        ] {
            root.update(cx, |root, cx| {
                root.upsert_session_message(
                    acp_v2::SessionMessage::new(message_id)
                        .sender_session_id(root_session_id.clone())
                        .recipient_session_id(acp_v2::SessionId::new("child"))
                        .content(vec![text.into()]),
                    cx,
                )
            })
            .expect("outgoing message");
        }
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("subagent-card-0").is_some(),
            "the first message to the subagent is its card"
        );
        assert!(
            cx.debug_bounds("subagent-card-1").is_none()
                && cx.debug_bounds("session-message-participant-1").is_some(),
            "a later message to the same subagent stays a row"
        );
        assert!(
            cx.debug_bounds("stop-subagent-0").is_none(),
            "a subagent that does not advertise cancel cannot be stopped"
        );

        child.update(cx, |child, cx| {
            child
                .update_subagent_association(
                    &acp_v2::SubagentUpdate::new("child").description("Checks the **build**."),
                    cx,
                )
                .expect("child description")
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("subagent-description-0").is_none(),
            "descriptions do not replace the card title"
        );

        let thread_view = active_thread(&conversation_view, cx);
        thread_view.update_in(cx, |view, window, cx| {
            view.toggle_search(&crate::ToggleSearch, window, cx);
        });
        cx.run_until_parked();
        let bar = thread_view
            .read_with(cx, |view, _| view.thread_search_bar.clone())
            .expect("search bar");
        bar.update_in(cx, |bar, window, cx| {
            bar.query_editor.update(cx, |editor, cx| {
                editor.set_text("check", window, cx);
            });
            bar.update_matches(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            bar.read_with(cx, |bar, _| bar.match_count()),
            1,
            "the card does not show its message, so only the row's text matches"
        );

        child.update(cx, |child, cx| {
            child
                .update_subagent_association(
                    &acp_v2::SubagentUpdate::new("child").capabilities(
                        acp_v2::SubagentSessionCapabilities::new()
                            .cancel(acp_v2::SessionCancelCapabilities::new()),
                    ),
                    cx,
                )
                .expect("ACP subagent")
        });
        cx.run_until_parked();
        let stop = cx
            .debug_bounds("stop-subagent-0")
            .expect("a running subagent that advertises cancel can be stopped");
        cx.simulate_click(stop.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            connection.take_cancel_calls(),
            vec![acp_v2::SessionId::new("child")],
            "stopping cancels only the subagent"
        );

        child.update(cx, |child, cx| {
            child
                .update_session_state(
                    acp_v2::StateUpdate::Idle(
                        acp_v2::IdleStateUpdate::new().stop_reason(acp_v2::StopReason::Cancelled),
                    ),
                    cx,
                )
                .expect("reported state")
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("stop-subagent-0").is_none(),
            "an idle subagent cannot be stopped"
        );
        child.read_with(cx, |child, _| {
            let card = subagent_card::SubagentCardState::from_acp_subagent(child, None);
            assert_eq!(card.status, subagent_card::SubagentStatus::Canceled);
            assert_eq!(
                card.title(Some("Own title".into())).as_ref(),
                "Investigator"
            );
        });

        // The expanded card renders the subagent's own view of the message, a row that
        // names the parent.
        child
            .update(cx, |child, cx| {
                child.upsert_session_message(
                    acp_v2::SessionMessage::new("task")
                        .sender_session_id(root_session_id.clone())
                        .recipient_session_id(acp_v2::SessionId::new("child"))
                        .content(vec!["Check the failure".into()]),
                    cx,
                )
            })
            .expect("incoming message");
        thread_view.update(cx, |view, cx| {
            view.entry_view_state.update(cx, |state, _| {
                state.toggle_session_message_card_expansion(&acp_v2::MessageId::new("launch"))
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("subagent-card-0").is_some());
        assert!(cx.debug_bounds("subagent-description-0").is_some());
        child.update(cx, |child, cx| {
            child
                .update_subagent_association(
                    &acp_v2::SubagentUpdate::new("child")
                        .description(agent_client_protocol::schema::MaybeUndefined::Null),
                    cx,
                )
                .expect("clear child description")
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("subagent-description-0").is_none());
    }

    #[gpui::test]
    async fn test_each_linked_message_to_an_acp_subagent_is_its_own_card(cx: &mut TestAppContext) {
        use subagent_card::{SubagentCardState, SubagentEntries, SubagentStatus};

        init_test(cx);
        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let root =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let child_session_id = acp_v2::SessionId::new("child");
        let child = conversation_view.update(cx, |view, cx| {
            create_test_acp_subagent(
                root_session_id.clone(),
                "child",
                Rc::new(connection.clone()),
                view.project.clone(),
                cx,
            )
        });
        // Each ACP notification is applied in its own update, as here.
        root.update(cx, |root, cx| root.register_subagent(child.clone(), cx));
        let to_child = |message_id: &str| {
            acp_v2::SessionMessage::new(message_id)
                .sender_session_id(root_session_id.clone())
                .recipient_session_id(child_session_id.clone())
                .content(vec![message_id.into()])
        };
        let delegate = |sent: &str, received: &str, cx: &mut VisualTestContext| {
            root.update(cx, |root, cx| {
                root.upsert_session_message(
                    to_child(sent).recipient_message_id(acp_v2::MessageId::new(received)),
                    cx,
                )
            })
            .expect("outgoing view");
            child
                .update(cx, |child, cx| {
                    child.upsert_session_message(
                        to_child(received).sender_message_id(acp_v2::MessageId::new(sent)),
                        cx,
                    )
                })
                .expect("incoming view");
        };
        let report = |state: acp_v2::StateUpdate, cx: &mut VisualTestContext| {
            child
                .update(cx, |child, cx| child.update_session_state(state, cx))
                .expect("reported state");
        };
        let running = || acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new());
        // Long enough that the subagent's view overflows, so its scroll position shows.
        let long_text = vec!["Working"; 40].join("\n\n");
        let work = |message_id: &str, cx: &mut VisualTestContext| {
            child
                .update(cx, |child, cx| {
                    child.upsert_assistant_message(
                        acp_v2::AgentMessage::new(message_id)
                            .content(vec![long_text.as_str().into()]),
                        cx,
                    )
                })
                .expect("subagent work");
        };
        let cards = |cx: &mut VisualTestContext| {
            root.read_with(cx, |root, cx| {
                root.entries()
                    .iter()
                    .enumerate()
                    .map(|(entry_ix, entry)| {
                        let AgentThreadEntry::SessionMessage(message) = entry else {
                            panic!("expected session messages, got {entry:?}");
                        };
                        subagent_card::acp_subagent_card(root, entry_ix, message, cx).map(|card| {
                            let state = SubagentCardState::from_acp_subagent(
                                card.subagent.read(cx),
                                card.entries,
                            );
                            (card.entries, state.status)
                        })
                    })
                    .collect::<Vec<_>>()
            })
        };
        let entries = |start, end| Some(SubagentEntries { start, end });

        delegate("launch", "task-1", cx);
        report(running(), cx);
        work("work-1", cx);
        // The second message arrives while the subagent still works on the first.
        delegate("follow-up", "task-2", cx);
        work("work-2", cx);
        assert_eq!(
            cards(cx),
            vec![
                Some((entries(0, Some(1)), SubagentStatus::Running)),
                Some((entries(2, None), SubagentStatus::Running)),
            ],
            "each message covers its part of the subagent, and an earlier one without an \
             outcome yet shows the current state"
        );

        report(
            acp_v2::StateUpdate::Idle(
                acp_v2::IdleStateUpdate::new().stop_reason(acp_v2::StopReason::Refusal),
            ),
            cx,
        );
        delegate("retry", "task-3", cx);
        report(running(), cx);
        // A later message the subagent's view does not link to stays a row.
        root.update(cx, |root, cx| {
            root.upsert_session_message(to_child("unlinked"), cx)
        })
        .expect("outgoing view");
        assert_eq!(
            cards(cx),
            vec![
                Some((entries(0, Some(1)), SubagentStatus::Failed)),
                Some((entries(2, Some(3)), SubagentStatus::Failed)),
                Some((entries(4, None), SubagentStatus::Running)),
                None,
            ],
            "an earlier message shows the first outcome after it"
        );

        cx.run_until_parked();
        for selector in ["subagent-card-0", "subagent-card-1", "subagent-card-2"] {
            assert!(cx.debug_bounds(selector).is_some(), "{selector}");
        }
        assert!(
            cx.debug_bounds("subagent-card-3").is_none()
                && cx.debug_bounds("session-message-participant-3").is_some(),
            "the unlinked message is drawn as a row"
        );

        let parent_view = active_thread(&conversation_view, cx);
        let child_view = conversation_view
            .read_with(cx, |view, _| view.thread_view(&child_session_id))
            .expect("subagent view");
        let child_scroll_top = |cx: &mut VisualTestContext| {
            child_view.read_with(cx, |view, _| view.list_state.logical_scroll_top())
        };
        let open_fullscreen = |message_id: &str,
                               selector: &'static str,
                               cx: &mut VisualTestContext| {
            conversation_view.update_in(cx, |view, window, cx| {
                view.navigate_to_thread(root_session_id.clone(), window, cx)
            });
            parent_view.update(cx, |view, cx| {
                view.entry_view_state.update(cx, |state, _| {
                    if !state.is_session_message_card_expanded(&acp_v2::MessageId::new(message_id))
                    {
                        state.toggle_session_message_card_expansion(&acp_v2::MessageId::new(
                            message_id,
                        ));
                    }
                });
                cx.notify();
            });
            cx.run_until_parked();
            let toggle = cx.debug_bounds(selector).expect("full screen button");
            cx.simulate_click(toggle.center(), gpui::Modifiers::default());
            cx.run_until_parked();
            assert_eq!(active_thread(&conversation_view, cx), child_view);
        };

        child_view.update(cx, |view, cx| view.scroll_to_entry(4, cx));
        open_fullscreen("follow-up", "subagent-fullscreen-1", cx);
        assert_eq!(
            child_scroll_top(cx).item_ix,
            2,
            "a stopped card opens at the start of its part"
        );

        child_view.update(cx, |view, cx| view.scroll_to_entry(3, cx));
        open_fullscreen("retry", "subagent-fullscreen-2", cx);
        assert_eq!(
            child_scroll_top(cx).item_ix,
            3,
            "a running card leaves the subagent where it was"
        );
    }

    #[gpui::test]
    async fn test_acp_subagent_titlebar_stops_only_with_cancel(cx: &mut TestAppContext) {
        init_test(cx);
        let connection = StubAgentConnection::new();
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let root =
            active_thread(&conversation_view, cx).read_with(cx, |view, _| view.thread.clone());
        let root_session_id = root.read_with(cx, |thread, _| thread.session_id().clone());
        let child = conversation_view.update(cx, |view, cx| {
            create_test_acp_subagent(
                root_session_id,
                "child",
                Rc::new(connection.clone()),
                view.project.clone(),
                cx,
            )
        });
        child.update(cx, |child, cx| {
            child
                .update_session_state(
                    acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                    cx,
                )
                .expect("reported state")
        });
        root.update(cx, |root, cx| root.register_subagent(child.clone(), cx));
        cx.run_until_parked();
        conversation_view.update_in(cx, |view, window, cx| {
            view.navigate_to_thread(acp_v2::SessionId::new("child"), window, cx)
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("subagent-titlebar-stop").is_none(),
            "a running subagent that does not advertise cancel cannot be stopped"
        );

        child.update(cx, |child, cx| {
            child
                .update_subagent_association(
                    &acp_v2::SubagentUpdate::new("child").capabilities(
                        acp_v2::SubagentSessionCapabilities::new()
                            .cancel(acp_v2::SessionCancelCapabilities::new()),
                    ),
                    cx,
                )
                .expect("ACP subagent")
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("subagent-titlebar-stop").is_some());
    }

    #[gpui::test]
    async fn test_release_policy_does_not_disable_explicit_close(cx: &mut TestAppContext) {
        init_test(cx);
        for replace_state in [false, true] {
            let connection = StubAgentConnection::new()
                .with_supports_close_session(true)
                .with_close_sessions_on_release(false);
            let (conversation_view, cx) =
                setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
            conversation_view.read_with(cx, |view, _| {
                let connection = &view.as_connected().expect("connected").connection;
                assert!(connection.supports_close_session());
                assert!(!connection.should_close_sessions_on_release());
            });
            conversation_view
                .update(cx, |view, cx| {
                    view.as_connected()
                        .expect("connected")
                        .close_all_sessions(cx)
                })
                .await
                .expect("explicit close remains available");
            assert_eq!(connection.take_close_session_calls().len(), 1);
            if replace_state {
                conversation_view.update(cx, |view, cx| {
                    view.set_server_state(
                        ServerState::LoadError {
                            error: LoadError::Other("replacement".into()),
                        },
                        cx,
                    )
                });
            } else {
                drop(conversation_view);
            }
            cx.update(|_, _| ());
            cx.run_until_parked();
            assert!(
                connection.take_close_session_calls().is_empty(),
                "release must not terminate autonomous work"
            );
        }
    }

    #[gpui::test]
    async fn test_close_all_sessions_waits_for_all_results_and_preserves_failures(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let connection = StubAgentConnection::new()
            .with_supports_close_session(true)
            .with_close_sessions_on_release(false);
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::new(connection.clone()), cx).await;
        let second = conversation_view
            .update(cx, |view, cx| {
                Rc::new(connection.clone()).new_session(
                    view.project.clone(),
                    view.project.read(cx).default_path_list(cx),
                    cx,
                )
            })
            .await
            .expect("second session");
        conversation_view.update_in(cx, |view, window, cx| {
            let session_id = second.read(cx).session_id().clone();
            let conversation = view.as_connected().expect("connected").conversation.clone();
            conversation.update(cx, |conversation, cx| {
                conversation.register_thread(second.clone(), cx)
            });
            let thread_view = view.new_thread_view(second, conversation, false, None, window, cx);
            view.as_connected_mut()
                .expect("connected")
                .threads
                .insert(session_id, thread_view);
        });
        let first_response = connection.defer_next_close_response();
        let second_response = connection.defer_next_close_response();
        let mut closing = conversation_view.update(cx, |view, cx| {
            view.as_connected()
                .expect("connected")
                .close_all_sessions(cx)
        });
        let calls = connection.take_close_session_calls();
        let [first_id, second_id] = calls.as_slice() else {
            panic!("both closes must be initiated before a replacement can load")
        };
        drop(conversation_view);
        cx.update(|_, _| ());
        cx.run_until_parked();
        let first_error = agent_client_protocol::Error::new(-32042, "First close failed")
            .data(serde_json::json!({"retain": [null, 7]}));
        first_response
            .send(Err(first_error.clone().into()))
            .expect("first response");
        cx.run_until_parked();
        assert!(
            (&mut closing).now_or_never().is_none(),
            "one failure must not abandon the other close"
        );
        second_response
            .send(Err(anyhow!("Second close failed")))
            .expect("second response");
        let error = closing.await.expect_err("all failures must be returned");
        let failures = &error
            .downcast_ref::<SessionCloseErrors>()
            .expect("batch failures")
            .failures;
        assert_eq!(failures.len(), 2);
        assert!(failures.iter().any(|(id, error)| id == first_id
            && error.downcast_ref::<agent_client_protocol::Error>() == Some(&first_error)));
        assert!(
            failures
                .iter()
                .any(|(id, error)| id == second_id && error.to_string() == "Second close failed")
        );
        let message = error.to_string();
        assert!(message.contains(first_id.0.as_ref()) && message.contains(second_id.0.as_ref()));
        assert!(message.contains("First close failed") && message.contains("Second close failed"));
    }

    #[gpui::test]
    async fn test_close_session_returns_error_when_unsupported(cx: &mut TestAppContext) {
        init_test(cx);

        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;

        cx.run_until_parked();

        let result = conversation_view
            .update(cx, |view, cx| {
                let connected = view.as_connected().expect("Should be connected");
                assert!(
                    !connected.connection.supports_close_session(),
                    "StubAgentConnection should not support close"
                );
                let thread_view = connected
                    .threads
                    .values()
                    .next()
                    .expect("Should have at least one thread");
                let session_id = thread_view.read(cx).thread.read(cx).session_id().clone();
                connected.connection.clone().close_session(&session_id, cx)
            })
            .await;

        assert!(
            result.is_err(),
            "close_session should return an error when close is not supported"
        );
        assert!(
            result.unwrap_err().to_string().contains("not supported"),
            "Error message should indicate that closing is not supported"
        );
    }

    async fn setup_pending_scroll_restore(
        tool_call_count: usize,
        cx: &mut TestAppContext,
    ) -> (Entity<ThreadView>, &mut VisualTestContext) {
        let (conversation_view, cx) =
            setup_conversation_view(StubAgentServer::default_response(), cx).await;
        add_to_workspace_with_size(conversation_view.clone(), true, cx);
        let conversation = active_thread(&conversation_view, cx)
            .read_with(cx, |view, _| view.conversation.clone());
        let thread = conversation_view.update(cx, |view, cx| {
            create_test_acp_thread(
                None,
                "restore-scroll",
                Rc::new(StubAgentConnection::new()),
                view.project.clone(),
                cx,
            )
        });

        let reply = "Long reply line.\n\n".repeat(200);
        let result = thread.update(cx, |thread, cx| -> Result<()> {
            for turn in 0..4 {
                thread.handle_session_update(
                    acp_v1::SessionUpdate::UserMessageChunk(acp_v1::ContentChunk::new(
                        format!("Prompt {turn}").into(),
                    )),
                    cx,
                )?;
                thread.handle_session_update(
                    acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                        reply.clone().into(),
                    )),
                    cx,
                )?;
            }
            for index in 0..tool_call_count {
                thread.handle_session_update(
                    acp_v1::SessionUpdate::ToolCall(
                        acp_v1::ToolCall::new(
                            acp_v1::ToolCallId::new(format!("tool-{index}")),
                            format!("Tool {index}"),
                        )
                        .kind(acp_v1::ToolKind::Other)
                        .status(acp_v1::ToolCallStatus::Completed),
                    ),
                    cx,
                )?;
            }
            assert_eq!(thread.entries().len(), 8 + tool_call_count);
            assert!(matches!(
                thread.entries().get(5),
                Some(AgentThreadEntry::AssistantMessage(_))
            ));
            thread.set_ui_scroll_position(Some(ListOffset {
                item_ix: 5,
                offset_in_item: px(40.0),
            }));
            Ok(())
        });
        assert!(result.is_ok(), "{result:?}");

        let thread_view = conversation_view.update_in(cx, |view, window, cx| {
            conversation.update(cx, |conversation, cx| {
                conversation.register_thread(thread.clone(), cx);
            });
            view.new_thread_view(thread, conversation, false, None, window, cx)
        });
        (thread_view, cx)
    }

    fn draw_restored_thread(thread_view: &Entity<ThreadView>, cx: &mut VisualTestContext) {
        cx.draw(
            point(px(0.0), px(0.0)),
            size(px(800.0), px(600.0)),
            |_, _| thread_view.clone().into_any_element(),
        );
    }

    #[derive(Clone)]
    struct CloseCapableConnection {
        closed_sessions: Arc<Mutex<Vec<acp_v2::SessionId>>>,
    }

    impl CloseCapableConnection {
        fn new() -> Self {
            Self {
                closed_sessions: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl AgentConnection for CloseCapableConnection {
        fn agent_id(&self) -> AgentId {
            AgentId::new("close-capable")
        }

        fn telemetry_id(&self) -> SharedString {
            "close-capable".into()
        }

        fn new_session(
            self: Rc<Self>,
            project: Entity<Project>,
            work_dirs: PathList,
            cx: &mut gpui::App,
        ) -> Task<gpui::Result<Entity<AcpThread>>> {
            let action_log = cx.new(|_| ActionLog::new(project.clone()));
            let thread = cx.new(|cx| {
                AcpThread::new(
                    None,
                    Some("CloseCapableConnection".into()),
                    Some(work_dirs),
                    self,
                    project,
                    action_log,
                    acp_v2::SessionId::new("close-capable-session"),
                    watch::Receiver::constant(
                        acp_v2::PromptCapabilities::new()
                            .image(acp_v2::PromptImageCapabilities::new())
                            .audio(acp_v2::PromptAudioCapabilities::new())
                            .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                    ),
                    cx,
                )
            });
            Task::ready(Ok(thread))
        }

        fn supports_close_session(&self) -> bool {
            true
        }

        fn close_session(
            self: Rc<Self>,
            session_id: &acp_v2::SessionId,
            _cx: &mut App,
        ) -> Task<Result<()>> {
            self.closed_sessions.lock().push(session_id.clone());
            Task::ready(Ok(()))
        }

        fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
            &[]
        }

        fn authenticate(
            &self,
            _method_id: acp_v2::AuthMethodId,
            _cx: &mut App,
        ) -> Task<gpui::Result<()>> {
            Task::ready(Ok(()))
        }

        fn prompt(
            &self,
            _params: acp_v2::PromptRequest,
            _cx: &mut App,
        ) -> Task<gpui::Result<acp_v1::PromptResponse>> {
            Task::ready(Ok(acp_v1::PromptResponse::new(acp_v1::StopReason::EndTurn)))
        }

        fn cancel(&self, _session_id: &acp_v2::SessionId, _cx: &mut App) -> anyhow::Result<()> {
            Ok(())
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }
    }
}
