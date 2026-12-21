mod db;
mod global_skills;
mod legacy_thread;
mod native_agent_server;
pub mod outline;
mod pattern_extraction;
mod sandboxing;
mod templates;
#[cfg(test)]
mod tests;
mod thread;
mod thread_store;
mod tool_permissions;
mod tools;

use context_server::ContextServerId;
pub use db::*;
pub use global_skills::*;
use itertools::Itertools;
pub use native_agent_server::NativeAgentServer;
use parking_lot::Mutex;
pub use pattern_extraction::*;
pub use sandboxing::{
    SANDBOX_WRITE_EXCEPTIONS, ThreadSandbox, sandbox_worktree_writable_paths,
    settings_sandbox_policy, settings_thread_sandbox,
};
pub use shell_command_parser::extract_commands;
pub use templates::*;
pub use thread::*;
pub use thread_store::*;
pub use tool_permissions::*;
pub use tools::*;

use acp_thread::{
    AcpThread, AgentModelId, AgentModelSelector, AgentSessionInfo, AgentSessionList,
    AgentSessionListRequest, AgentSessionListResponse, ClientUserMessageId, ProcessOutput,
    TokenUsageRatio,
};
use agent_client_protocol::v2::schema as acp_v2;
use agent_skills::{
    AGENTS_DIR_NAME, MAX_SKILL_DESCRIPTIONS_SIZE, MAX_SKILL_FILE_SIZE, ProjectSkillGroup,
    SKILL_FILE_NAME, Skill, SkillIndex, SkillLoadError, SkillLoadWarning, SkillScopeId,
    SkillSource, SkillSummary, builtin_skills, global_skills_dir, load_skills_from_directory,
    parse_skill_frontmatter, project_skills_relative_path, read_skill_body_from_content,
};
use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Utc};
use collections::{HashMap, HashSet, IndexMap};

use fs::Fs;
use futures::channel::{mpsc, oneshot};
use futures::future::Shared;
use futures::{FutureExt as _, StreamExt as _, future};
use gpui::{
    App, AppContext, AsyncApp, Context, Entity, EntityId, SharedString, Subscription, Task,
    TaskExt, WeakEntity,
};
use language_model::{
    IconOrSvg, LanguageModel, LanguageModelId, LanguageModelProvider, LanguageModelProviderId,
    LanguageModelRegistry,
};
use project::{
    AgentId, Project, ProjectItem, ProjectPath, Worktree, WorktreeId,
    trusted_worktrees::TrustedWorktrees,
};
use prompt_store::{ProjectContext, RULES_FILE_NAMES, RulesFileContext, WorktreeContext};
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use settings::{LanguageModelSelection, Settings as _, update_settings_file};
use std::any::Any;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use util::ResultExt;
use util::path_list::PathList;
use util::rel_path::RelPath;

const MAXIMUM_RETRY_JITTER_FRACTION: f64 = 0.1;

pub(crate) fn jitter_retry_delay(delay: Duration) -> Duration {
    let jitter = delay.mul_f64(rand::rng().random_range(0.0..MAXIMUM_RETRY_JITTER_FRACTION));
    delay.checked_add(jitter).unwrap_or(Duration::MAX)
}

#[cfg(test)]
pub(crate) fn maximum_retry_delay_with_jitter(delay: Duration) -> Duration {
    let maximum_jitter = delay.mul_f64(MAXIMUM_RETRY_JITTER_FRACTION);
    delay.checked_add(maximum_jitter).unwrap_or(Duration::MAX)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectSnapshot {
    pub worktree_snapshots: Vec<project::telemetry_snapshot::TelemetryWorktreeSnapshot>,
    pub timestamp: DateTime<Utc>,
}

pub struct RulesLoadingError {
    pub message: SharedString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SkillLoadingIssueKind {
    LoadFailed,
    DescriptionTooLong,
    CatalogBudgetExceeded,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SkillLoadingIssue {
    pub project_id: EntityId,
    pub path: PathBuf,
    pub message: SharedString,
    pub kind: SkillLoadingIssueKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SkillLoadingIssueData {
    path: PathBuf,
    message: String,
    kind: SkillLoadingIssueKind,
}

impl SkillLoadingIssueData {
    fn from_load_error(error: SkillLoadError) -> Self {
        Self {
            path: error.path,
            message: error.message,
            kind: SkillLoadingIssueKind::LoadFailed,
        }
    }

    fn from_load_warning(skill: &Skill, warning: &SkillLoadWarning) -> Self {
        let kind = match warning {
            SkillLoadWarning::DescriptionTooLong { .. } => {
                SkillLoadingIssueKind::DescriptionTooLong
            }
        };
        Self {
            path: skill.skill_file_path.clone(),
            message: warning.message(),
            kind,
        }
    }

    fn catalog_budget_exceeded(path: PathBuf, message: String) -> Self {
        Self {
            path,
            message,
            kind: SkillLoadingIssueKind::CatalogBudgetExceeded,
        }
    }
}

/// Emitted whenever the set of skill loading issues for a project changes.
/// The `issues` field is the full replacement list; subscribers should treat
/// it as a snapshot rather than appending. An empty `issues` list means all
/// previously-reported issues have been resolved.
#[derive(Clone, Debug)]
pub struct SkillLoadingIssuesUpdated {
    pub project_id: EntityId,
    pub issues: Vec<SkillLoadingIssue>,
}

#[derive(Clone, Debug)]
pub struct NativeAvailableSkill {
    pub name: String,
    pub description: String,
    pub source: SharedString,
    pub skill_file_path: PathBuf,
    pub warning: Option<SharedString>,
}

impl From<&Skill> for NativeAvailableSkill {
    fn from(skill: &Skill) -> Self {
        Self {
            name: skill.name.clone(),
            description: skill.description.clone(),
            source: skill.source.display_label().to_string().into(),
            skill_file_path: skill.skill_file_path.clone(),
            warning: skill
                .load_warnings
                .first()
                .map(|warning| warning.message().into()),
        }
    }
}

pub const COMPACT_COMMAND_NAME: &str = "compact";

/// Returns the set of MCP prompt names that must be server-qualified
/// (`/<server>.<name>`) to stay unambiguous in the slash-command popup: names
/// shared by more than one MCP prompt, or names colliding with a reserved
/// built-in command (e.g. `/compact`). A built-in always wins an unqualified
/// invocation, so colliding MCP prompts are only reachable when prefixed.
fn ambiguous_mcp_prompt_names<'a>(
    reserved: impl IntoIterator<Item = &'a str>,
    prompt_names: impl IntoIterator<Item = &'a str>,
) -> HashSet<&'a str> {
    let mut counts: HashMap<&str, usize> = HashMap::default();
    for name in reserved.into_iter().chain(prompt_names) {
        *counts.entry(name).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .filter_map(|(name, count)| (count > 1).then_some(name))
        .collect()
}

struct ProjectState {
    project: Entity<Project>,
    project_context: Entity<ProjectContext>,
    skills: Arc<Vec<Skill>>,
    skill_loading_issues: Vec<SkillLoadingIssue>,
    project_context_needs_refresh: watch::Sender<()>,
    _maintain_project_context: Task<Result<()>>,
    context_server_registry: Entity<ContextServerRegistry>,
    _subscriptions: Vec<Subscription>,
}

/// A thread snapshot captured for persistence. Building it clones the thread's
/// messages (cheap `Arc` clones) so the background save can serialize without
/// racing the foreground mutation of the live thread.
struct PendingThreadSave {
    folder_paths: PathList,
    db_thread: Task<DbThread>,
}

/// Holds both the internal Thread and the AcpThread for a session
struct Session {
    /// The internal thread that processes messages
    thread: Entity<Thread>,
    /// The ACP thread that handles protocol communication
    acp_thread: WeakEntity<acp_thread::AcpThread>,
    execution: Option<NativeExecution>,
    pending_cancellation: watch::Sender<()>,
    project_id: EntityId,
    /// Latest snapshot to persist. Overwritten in place on every save request;
    /// the single save worker drains it, coalescing bursts into one write.
    pending_save: Arc<Mutex<Option<PendingThreadSave>>>,
    last_streaming_save_key: Option<StreamingSaveKey>,
    last_draft_prompt_revision: Option<usize>,
    save_wake: watch::Sender<()>,
    save_worker: Task<Result<()>>,
    _subscriptions: Vec<Subscription>,
}

type NativeCompletion =
    Shared<oneshot::Receiver<std::result::Result<acp_v2::StopReason, Arc<anyhow::Error>>>>;

#[derive(Clone, Copy)]
enum NativeCancellation {
    InterruptedByFollowUp,
    Cancelled,
}

struct NativeExecution {
    _driver: Task<()>,
    message_id: ClientUserMessageId,
    retry_action: Option<NativeRetryAction>,
    cancellation: Option<oneshot::Sender<NativeCancellation>>,
    completion: NativeCompletion,
}

#[derive(Clone)]
enum NativeRetryAction {
    Prompt(Vec<acp_v2::ContentBlock>),
    Mcp {
        prompt_name: String,
        server_id: ContextServerId,
        arguments: HashMap<String, String>,
        content: Vec<acp_v2::ContentBlock>,
    },
    Skill {
        skill: Skill,
        content: Vec<acp_v2::ContentBlock>,
    },
    Compact,
}

impl NativeRetryAction {
    fn for_prompt(
        content: Vec<acp_v2::ContentBlock>,
        project_state: &ProjectState,
        cx: &App,
    ) -> Self {
        if let Some(parsed_command) = Command::parse(&content) {
            if parsed_command.is_unqualified(COMPACT_COMMAND_NAME) {
                return Self::Compact;
            }

            // Skill scope qualifiers (`/:<name>` and
            // `/<worktree>:<name>`) use a colon separator that can't
            // collide with MCP's `/<server>.<name>` grammar. The popup
            // inserts a qualified form for every skill so picking the
            // global row unambiguously runs the global skill even when
            // a same-named project-local one exists.
            if let Some(scope) = parsed_command.skill_scope
                && let Some(skill) = project_state.skills.iter().find(|skill| {
                    skill.name == parsed_command.prompt_name && skill.source.matches_scope(scope)
                })
            {
                return Self::Skill {
                    skill: skill.clone(),
                    content,
                };
            }

            // MCP prompts and skills both register slash commands. MCP
            // prompts are checked first — if a user has both an MCP prompt
            // and a skill with the same name, the MCP prompt wins (matching
            // the order they appear in the catalog).
            let registry = project_state.context_server_registry.read(cx);
            let explicit_server_id = parsed_command
                .explicit_server_id
                .map(|server_id| ContextServerId(server_id.into()));

            if let Some(prompt) =
                registry.find_prompt(explicit_server_id.as_ref(), parsed_command.prompt_name)
            {
                let arguments = if !parsed_command.arg_value.is_empty()
                    && let Some(arg_name) = prompt
                        .prompt
                        .arguments
                        .as_ref()
                        .and_then(|args| args.first())
                        .map(|arg| arg.name.clone())
                {
                    HashMap::from_iter([(arg_name, parsed_command.arg_value.to_string())])
                } else {
                    Default::default()
                };
                return Self::Mcp {
                    prompt_name: prompt.prompt.name.clone(),
                    server_id: prompt.server_id.clone(),
                    arguments,
                    content,
                };
            }

            // Unqualified skill match (`/skill-name` with no scope
            // prefix and no MCP server prefix). Slash commands work
            // for *all* skills regardless of `disable_model_invocation`
            // — that flag only hides the skill from the model's catalog.
            // The user explicitly typed the name, so they get to invoke
            // it.
            //
            // Inlined rather than calling `apply_skill_overrides` so
            // we don't clone the entire skill list on every prompt
            // (including prompts like `/help` that aren't skills at
            // all). The resolution rule matches the override-applied
            // view: among skills with the matching name, pick the one
            // with the highest source precedence, so the slash command
            // picks the same entry the model sees in its catalog.
            // Ties (e.g. two project-local skills from different
            // worktrees) resolve to the first in iteration order to
            // match `apply_skill_overrides`.
            if parsed_command.explicit_server_id.is_none()
                && parsed_command.skill_scope.is_none()
                && !project_state.skills.is_empty()
            {
                let prompt_name = parsed_command.prompt_name;
                let resolved = project_state
                    .skills
                    .iter()
                    .filter(|skill| skill.name == prompt_name)
                    .reduce(|best, candidate| {
                        if candidate.source.precedence() > best.source.precedence() {
                            candidate
                        } else {
                            best
                        }
                    });
                if let Some(skill) = resolved {
                    return Self::Skill {
                        skill: skill.clone(),
                        content,
                    };
                }
            }
        }
        Self::Prompt(content)
    }
}

impl Session {
    fn draft_prompt(&self, cx: &App) -> Option<Vec<acp_v2::ContentBlock>> {
        match self.acp_thread.upgrade() {
            Some(acp_thread) => acp_thread.read(cx).draft_prompt().map(Vec::from),
            None => self.thread.read(cx).draft_prompt().map(Vec::from),
        }
    }

    fn draft_prompt_revision(&self, cx: &App) -> Option<usize> {
        self.acp_thread
            .upgrade()
            .map(|acp_thread| acp_thread.read(cx).draft_prompt_revision())
    }

    fn can_skip_save_while_streaming(&self, cx: &App) -> bool {
        // Streaming notifies the thread once per chunk, but `to_db` doesn't
        // include the streaming message, so those notifies have nothing new to save.
        let thread = self.thread.read(cx);
        thread.is_streaming_message()
            && self
                .last_streaming_save_key
                .as_ref()
                .is_some_and(|key| *key == thread.streaming_save_key())
            && self.last_draft_prompt_revision == self.draft_prompt_revision(cx)
    }
}

struct PendingSession {
    task: Shared<Task<Result<Entity<AcpThread>, Arc<anyhow::Error>>>>,
}

pub struct LanguageModels {
    /// Access language model by ID
    models: HashMap<AgentModelId, LanguageModel>,
    /// Cached list for returning language model information
    model_list: acp_thread::AgentModelList,
    refresh_models_rx: watch::Receiver<()>,
    refresh_models_tx: watch::Sender<()>,
}

impl LanguageModels {
    fn new(cx: &mut App) -> Self {
        let (refresh_models_tx, refresh_models_rx) = watch::channel(());
        LanguageModelRegistry::global(cx)
            .update(cx, |registry, cx| registry.authenticate_providers(cx));

        let mut this = Self {
            models: HashMap::default(),
            model_list: acp_thread::AgentModelList::Grouped(IndexMap::default()),
            refresh_models_rx,
            refresh_models_tx,
        };
        this.refresh_list(cx);
        this
    }

    fn refresh_list(&mut self, cx: &App) {
        let providers = LanguageModelRegistry::global(cx)
            .read(cx)
            .providers()
            .into_iter()
            .filter(|provider| provider.is_authenticated(cx))
            .collect::<Vec<_>>();

        let mut language_model_list = IndexMap::default();
        let mut recommended_models = HashSet::default();

        let mut recommended = Vec::new();
        for provider in &providers {
            for model in provider.recommended_models(cx) {
                recommended_models.insert((model.provider_id(), model.id()));
                recommended.push(Self::map_language_model_to_info(&model, provider));
            }
        }
        if !recommended.is_empty() {
            language_model_list.insert(
                acp_thread::AgentModelGroupName("Recommended".into()),
                recommended,
            );
        }

        let mut models = HashMap::default();
        for provider in providers {
            let mut provider_models = Vec::new();
            for model in provider.provided_models(cx) {
                let model_info = Self::map_language_model_to_info(&model, &provider);
                let model_id = model_info.id.clone();
                provider_models.push(model_info);
                models.insert(model_id, model);
            }
            if !provider_models.is_empty() {
                language_model_list.insert(
                    acp_thread::AgentModelGroupName(provider.name().0),
                    provider_models,
                );
            }
        }

        self.models = models;
        self.model_list = acp_thread::AgentModelList::Grouped(language_model_list);
        self.refresh_models_tx.send(()).ok();
    }

    fn watch(&self) -> watch::Receiver<()> {
        self.refresh_models_rx.clone()
    }

    pub fn notify_model_selection_changed(&mut self) {
        self.refresh_models_tx.send(()).ok();
    }

    pub fn model_from_id(&self, model_id: &AgentModelId) -> Option<LanguageModel> {
        self.models.get(model_id).cloned()
    }

    fn map_language_model_to_info(
        model: &LanguageModel,
        provider: &Arc<dyn LanguageModelProvider>,
    ) -> acp_thread::AgentModelInfo {
        acp_thread::AgentModelInfo {
            id: Self::model_id(model),
            name: model.name().0,
            description: None,
            icon: Some(match provider.icon() {
                IconOrSvg::Svg(path) => acp_thread::AgentModelIcon::Path(path),
                IconOrSvg::Icon(name) => acp_thread::AgentModelIcon::Named(name),
            }),
            is_latest: model.is_latest(),
            cost: model.model_cost_info().map(|cost| cost.to_shared_string()),
            disabled: model.is_disabled(),
        }
    }

    fn model_id(model: &LanguageModel) -> AgentModelId {
        AgentModelId::new(format!("{}/{}", model.provider_id().0, model.id().0))
    }
}

/// Implemented by the UI layer to provide the ability for agent tools to create
/// sibling threads that appear in the agent panel.
///
/// `agent_ui::AgentPanel` installs an implementation of this trait on the
/// `NativeAgent` when it sets up a connection. Tools in a native-agent thread
/// then discover and use the host via `NativeThreadEnvironment`. The UI side
/// is responsible for keeping the installed host current; a host whose
/// backing UI has been torn down will fail its first request with a clear
/// error rather than being detected up front.
pub trait SiblingThreadHost {
    fn create_sibling_thread(
        &self,
        request: SiblingThreadRequest,
        cx: &mut AsyncApp,
    ) -> Task<Result<SiblingThreadInfo>>;

    fn list_available_agents(&self, cx: &mut App) -> Result<AvailableAgents>;
}

pub struct NativeAgent {
    /// Session ID -> Session mapping
    sessions: HashMap<acp_v2::SessionId, Session>,
    pending_sessions: HashMap<acp_v2::SessionId, PendingSession>,
    thread_store: Entity<ThreadStore>,
    /// Project-specific state keyed by project EntityId
    projects: HashMap<EntityId, ProjectState>,
    /// Shared templates for all threads
    templates: Arc<Templates>,
    /// Cached model information
    models: LanguageModels,
    /// Handler installed by the UI for `create_thread` / `list_agents_and_models` tools.
    sibling_thread_host: Option<Rc<dyn SiblingThreadHost>>,
    fs: Arc<dyn Fs>,
    _subscriptions: Vec<Subscription>,
    /// Tracks the lifecycle of global skills directory observation. We
    /// don't eagerly watch (or even check for) `~/.agents/skills/` at
    /// startup; users who never engage with the agent panel pay zero
    /// filesystem cost. The watch is kicked off lazily by
    /// [`Self::ensure_skills_scan_started`], which is called from the
    /// three agent-panel interaction points: input box focus, slash
    /// autocomplete, and conversation submit.
    skills_state: SkillsState,
}

#[derive(Default)]
enum SkillsState {
    /// No scan or watch is active. A user-interaction trigger will kick
    /// off a fresh scan.
    #[default]
    Idle,
    /// A one-shot scan task is in flight. It checks whether
    /// `~/.agents/skills/` exists; if so, transitions to `Watching`,
    /// otherwise back to `Idle`.
    Scanning,
    /// A watch task is observing `~/.agents/skills/`. It transitions
    /// back to `Idle` if the watched directory itself is removed.
    Watching,
}

impl gpui::EventEmitter<SkillLoadingIssuesUpdated> for NativeAgent {}

static RULES_FILE_REL_PATHS: LazyLock<Vec<Arc<RelPath>>> = LazyLock::new(|| {
    RULES_FILE_NAMES
        .iter()
        .filter_map(|name| {
            RelPath::from_unix_str(name)
                .ok()
                .map(|path| path.into_arc())
        })
        .collect()
});

static AGENTS_PREFIX: LazyLock<Option<Arc<RelPath>>> = LazyLock::new(|| {
    RelPath::from_unix_str(AGENTS_DIR_NAME)
        .ok()
        .map(|path| path.into_arc())
});

static SKILLS_PREFIX: LazyLock<Option<Arc<RelPath>>> = LazyLock::new(|| {
    RelPath::from_unix_str(project_skills_relative_path())
        .ok()
        .map(|path| path.into_arc())
});

struct ProjectSkillFile {
    relative_path: Arc<RelPath>,
    display_path: PathBuf,
    size: u64,
}

async fn expand_worktree_directory(
    worktree: &Entity<Worktree>,
    path: &RelPath,
    cx: &mut AsyncApp,
) -> Result<()> {
    let expand_task = worktree.update(cx, |worktree, cx| {
        let entry_id = worktree
            .entry_for_path(path)
            .filter(|entry| entry.is_dir())
            .map(|entry| entry.id);
        entry_id.and_then(|entry_id| worktree.expand_entry(entry_id, cx))
    });

    if let Some(expand_task) = expand_task {
        expand_task.await?;
    }

    Ok(())
}

async fn expand_project_skills_directories(
    worktree: &Entity<Worktree>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let agents_dir = RelPath::from_unix_str(AGENTS_DIR_NAME)?;
    let Some(skills_prefix) = SKILLS_PREFIX.as_ref() else {
        return Ok(());
    };

    expand_worktree_directory(worktree, agents_dir, cx).await?;
    expand_worktree_directory(worktree, skills_prefix, cx).await?;

    let skill_dirs = worktree.update(cx, |worktree, _cx| {
        worktree
            .child_entries(skills_prefix)
            .filter(|entry| entry.is_dir())
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>()
    });
    for skill_dir in skill_dirs {
        expand_worktree_directory(worktree, &skill_dir, cx).await?;
    }

    Ok(())
}

fn project_skill_files_from_worktree(worktree: &Worktree) -> Vec<ProjectSkillFile> {
    let Some(skills_prefix) = SKILLS_PREFIX.as_ref() else {
        return Vec::new();
    };
    let Ok(skill_file_name) = RelPath::from_unix_str(SKILL_FILE_NAME) else {
        return Vec::new();
    };

    let mut skill_files = Vec::new();
    for skill_dir in worktree.child_entries(skills_prefix) {
        if !skill_dir.is_dir() {
            continue;
        }

        let relative_path = skill_dir.path.join(skill_file_name);
        let Some(skill_file) = worktree.entry_for_path(&relative_path) else {
            continue;
        };
        if !skill_file.is_file() || skill_file.is_fifo {
            continue;
        }

        skill_files.push(ProjectSkillFile {
            display_path: worktree.absolutize(&relative_path),
            relative_path: relative_path.into(),
            size: skill_file.size,
        });
    }

    skill_files.sort_by(|a, b| {
        a.relative_path
            .as_unix_str()
            .cmp(b.relative_path.as_unix_str())
    });
    skill_files
}

impl NativeAgent {
    pub fn new(
        thread_store: Entity<ThreadStore>,
        templates: Arc<Templates>,
        fs: Arc<dyn Fs>,
        cx: &mut App,
    ) -> Entity<NativeAgent> {
        log::debug!("Creating new NativeAgent");

        cx.new(|cx| {
            let subscriptions = vec![
                cx.subscribe(
                    &LanguageModelRegistry::global(cx),
                    Self::handle_models_updated_event,
                ),
                // Flush thread content on quit so an in-flight async save
                // can't leave a thread orphaned ("no thread found with ID").
                cx.on_app_quit(Self::flush_threads_on_quit),
                // A project can be here without a session, so closing sessions
                // doesn't remove every project's skills from the index.
                cx.on_release(|this, cx| {
                    let index = cx.default_global::<SkillIndex>();
                    for project_id in this.projects.keys() {
                        index.remote_global_skills.remove(project_id);
                    }
                }),
            ];

            if !cx.has_global::<SkillIndex>() {
                cx.set_global(SkillIndex::default());
            }

            Self {
                sessions: HashMap::default(),
                pending_sessions: HashMap::default(),
                thread_store,
                projects: HashMap::default(),
                templates,
                models: LanguageModels::new(cx),
                sibling_thread_host: None,
                fs,
                _subscriptions: subscriptions,
                skills_state: SkillsState::default(),
            }
        })
    }

    /// Kicks off a one-time scan of the global skills directory if one
    /// isn't already in progress and a watch isn't already active.
    ///
    /// Idempotent and cheap: returns immediately if a scan or watch is
    /// already running. The expected callers are user-interaction events
    /// from the agent panel (input focus, slash autocomplete, conversation
    /// submit); firing this from any of them is equivalent and safe to
    /// repeat.
    ///
    /// The scan itself runs detached on the foreground executor. If
    /// `~/.agents/skills/` exists it transitions state to
    /// [`SkillsState::Watching`] and starts a recursive watch;
    /// otherwise it transitions back to [`SkillsState::Idle`] so the
    /// next trigger retries (covering the case where the user creates
    /// the directory after the first scan).
    pub fn ensure_skills_scan_started(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.skills_state, SkillsState::Idle) {
            return;
        }
        self.skills_state = SkillsState::Scanning;
        let fs = self.fs.clone();
        cx.spawn(async move |this, cx| Self::run_skills_scan(this, fs, cx).await)
            .detach();
    }

    /// Remote projects get their global skills from the remote server instead.
    fn refresh_projects_with_local_global_skills(&mut self, cx: &App) {
        for state in self.projects.values_mut() {
            if !global_skills_are_remote(state.project.read(cx)) {
                state.project_context_needs_refresh.send(()).ok();
            }
        }
    }

    async fn run_skills_scan(this: WeakEntity<Self>, fs: Arc<dyn Fs>, cx: &mut AsyncApp) {
        let skills_dir = global_skills_dir();
        if !fs.is_dir(&skills_dir).await {
            // Skills directory doesn't exist; revert state so the next
            // user trigger retries.
            let _ = this.update(cx, |this, _cx| {
                this.skills_state = SkillsState::Idle;
            });
            return;
        }

        // Skills directory exists. Start a watch and trigger a refresh
        // of every project's context so the freshly-discovered skills
        // get loaded.
        let _ = this.update(cx, |this, cx| {
            cx.spawn({
                let fs = fs.clone();
                let skills_dir = skills_dir.clone();
                async move |this, cx| Self::run_skills_watch(this, fs, skills_dir, cx).await
            })
            .detach();
            this.skills_state = SkillsState::Watching;
            this.refresh_projects_with_local_global_skills(cx);
        });
    }

    async fn run_skills_watch(
        this: WeakEntity<Self>,
        fs: Arc<dyn Fs>,
        skills_dir: PathBuf,
        cx: &mut AsyncApp,
    ) {
        let watched_root_removed = agent_skills::watch_skills_dir(fs, skills_dir, || {
            this.update(cx, |this, cx| {
                this.refresh_projects_with_local_global_skills(cx);
            })
            .is_ok()
        })
        .await;
        if watched_root_removed {
            // Drop back to Idle so the next user trigger retries the scan
            // and rediscovers the directory if it's recreated.
            this.update(cx, |this, _cx| {
                this.skills_state = SkillsState::Idle;
            })
            .ok();
        }
    }

    pub fn set_sibling_thread_host(&mut self, host: Rc<dyn SiblingThreadHost>) {
        self.sibling_thread_host = Some(host);
    }

    pub fn sibling_thread_host(&self) -> Option<Rc<dyn SiblingThreadHost>> {
        self.sibling_thread_host.clone()
    }

    fn new_session(
        &mut self,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Entity<AcpThread> {
        let project_id = self.get_or_create_project_state(&project, cx);
        let project_state = &self.projects[&project_id];

        let registry = LanguageModelRegistry::read_global(cx);
        let available_count = registry.available_models(cx).count();
        log::debug!("Total available models: {}", available_count);

        let default_model = registry.default_model().and_then(|default_model| {
            self.models
                .model_from_id(&LanguageModels::model_id(&default_model))
        });
        let thread = cx.new(|cx| {
            Thread::new(
                project,
                project_state.project_context.clone(),
                project_state.context_server_registry.clone(),
                self.templates.clone(),
                default_model,
                cx,
            )
        });

        self.register_session(thread, project_id, cx)
    }

    fn register_session(
        &mut self,
        thread_handle: Entity<Thread>,
        project_id: EntityId,
        cx: &mut Context<Self>,
    ) -> Entity<AcpThread> {
        let connection = Rc::new(NativeAgentConnection(cx.entity()));

        let thread = thread_handle.read(cx);
        let session_id = thread.id().clone();
        let parent_session_id = thread.parent_thread_id();
        let title = thread.title();
        let is_subagent = thread.is_subagent();
        // A native subagent's title is the label its parent gave it.
        let subagent_title = title.clone();
        let draft_prompt = thread.draft_prompt().map(Vec::from);
        let scroll_position = thread.ui_scroll_position();
        let token_usage = thread.latest_token_usage();
        let project = thread.project.clone();
        let action_log = thread.action_log.clone();
        let prompt_capabilities_rx = thread.prompt_capabilities_rx.clone();
        let acp_thread = cx.new(|cx| {
            let mut acp_thread = acp_thread::AcpThread::new(
                parent_session_id,
                title,
                None,
                connection,
                project.clone(),
                action_log.clone(),
                session_id.clone(),
                prompt_capabilities_rx,
                cx,
            );
            if is_subagent {
                acp_thread.set_subagent_association(acp_thread::subagents::SubagentAssociation {
                    title: subagent_title,
                    description: None,
                    can_cancel: true,
                    cwd: None,
                    additional_directories: None,
                });
            }
            acp_thread.set_draft_prompt(draft_prompt, cx);
            acp_thread.set_ui_scroll_position(scroll_position);
            acp_thread.update_token_usage(token_usage, cx);
            acp_thread
        });

        let registry = LanguageModelRegistry::read_global(cx);
        let summarization_model = registry.thread_summary_model(cx);

        let weak = cx.weak_entity();
        let weak_thread = thread_handle.downgrade();
        thread_handle.update(cx, |thread, cx| {
            thread.set_summarization_model(summarization_model, cx);
            thread.add_default_tools(
                Rc::new(NativeThreadEnvironment {
                    acp_thread: acp_thread.downgrade(),
                    thread: weak_thread,
                    agent: weak.clone(),
                }) as _,
                cx,
            );
            // The resolver closure reads `state.skills` at invocation
            // time, so skills added or removed by the SKILL.md watcher
            // after the thread is constructed are still visible to the
            // model — without this, the catalog and tool would drift out
            // of sync until the session was reopened.
            thread.add_tool(SkillTool::with_body_resolver(
                skills_resolver_for_project(weak.clone(), project_id),
                skill_body_resolver_for_project(project.clone(), self.fs.clone()),
            ));
        });

        let subscriptions = vec![
            cx.subscribe(&thread_handle, Self::handle_thread_title_updated),
            cx.subscribe(&thread_handle, Self::handle_thread_token_usage_updated),
            cx.subscribe(
                &thread_handle,
                |this, thread, _: &crate::thread::CancellationRequested, cx| {
                    this.cancel_session(thread.read(cx).id());
                },
            ),
            cx.subscribe(&thread_handle, {
                let acp_thread = acp_thread.downgrade();
                move |_, _, event: &crate::thread::BackgroundNoticesAdded, cx| {
                    let acp_thread = acp_thread.clone();
                    let notices = event.0.clone();
                    // The conversation view takes the last entry to be the one each
                    // `NewEntry` event is about, so add one notice per update, as
                    // replaying a thread does, for each event to see its own entry.
                    cx.spawn(async move |_, cx| {
                        for notice in notices {
                            let content = notice
                                .content
                                .iter()
                                .cloned()
                                .map(acp_v2::ContentBlock::from)
                                .collect::<Vec<_>>();
                            acp_thread
                                .update(cx, |acp_thread, cx| {
                                    acp_thread.upsert_local_user_message(notice.id, content, cx)
                                })
                                .and_then(|result| result)
                                .log_err();
                        }
                    })
                    .detach();
                }
            }),
            cx.observe(&thread_handle, move |this, thread, cx| {
                this.save_thread(thread, cx)
            }),
            cx.subscribe(&acp_thread, |_this, thread, event, cx| {
                if matches!(
                    event,
                    acp_thread::AcpThreadEvent::ToolAuthorizationRequested(_)
                        | acp_thread::AcpThreadEvent::ToolAuthorizationReceived(_)
                        | acp_thread::AcpThreadEvent::ElicitationRequested(_)
                        | acp_thread::AcpThreadEvent::ElicitationResponded(_)
                        | acp_thread::AcpThreadEvent::EntriesRemoved(_)
                ) {
                    thread.update(cx, |thread, cx| thread.sync_local_action_state(cx));
                }
            }),
            cx.observe_release(&acp_thread, {
                let session_id = session_id.clone();
                let acp_thread_id = acp_thread.entity_id();
                move |this, released_acp_thread, cx| {
                    let draft_prompt = released_acp_thread.draft_prompt().map(Vec::from);
                    this.release_session(&session_id, acp_thread_id, draft_prompt, cx);
                }
            }),
        ];

        let (save_wake, save_wake_rx) = watch::channel(());
        let pending_save: Arc<Mutex<Option<PendingThreadSave>>> = Arc::new(Mutex::new(None));
        let database_future = ThreadsDatabase::connect(cx);
        let thread_store = self.thread_store.clone();
        let save_worker = cx.spawn({
            let pending_save = pending_save.clone();
            let session_id = session_id.clone();
            async move |_this, cx| {
                Self::run_save_worker(
                    session_id,
                    save_wake_rx,
                    pending_save,
                    database_future,
                    thread_store,
                    cx,
                )
                .await
            }
        });

        self.sessions.insert(
            session_id,
            Session {
                thread: thread_handle,
                acp_thread: acp_thread.downgrade(),
                execution: None,
                pending_cancellation: watch::channel(()).0,
                project_id,
                pending_save,
                last_streaming_save_key: None,
                last_draft_prompt_revision: None,
                save_wake,
                save_worker,
                _subscriptions: subscriptions,
            },
        );

        self.update_available_commands_for_project(project_id, cx);

        acp_thread
    }

    fn cancel_session(&mut self, session_id: &acp_v2::SessionId) {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return;
        };
        if session.pending_cancellation.send(()).is_err() {
            log::debug!("No pending native submissions to cancel");
        }
        if let Some(execution) = session.execution.as_mut()
            && let Some(sender) = execution.cancellation.take()
            && sender.send(NativeCancellation::Cancelled).is_err()
        {
            log::debug!("Native execution already completed");
        }
    }

    /// Stops, for the user, a subagent that works for the agent that started it by
    /// waiting for work it left in the background. No run of it is under way to
    /// cancel, so that work stops instead, and the agent that started it is told.
    /// Returns whether the subagent was waiting.
    fn stop_waiting_subagent(
        &mut self,
        session_id: &acp_v2::SessionId,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(subagent) = self
            .sessions
            .get(session_id)
            .map(|session| session.thread.clone())
        else {
            return false;
        };
        let (parent_session_id, title) = {
            let subagent = subagent.read(cx);
            if subagent.has_subagent_run() {
                return false;
            }
            let Some(parent_session_id) = subagent.parent_thread_id() else {
                return false;
            };
            (
                parent_session_id,
                subagent.title().unwrap_or_else(|| "Agent".into()),
            )
        };
        let Some(parent) = self.sessions.get(&parent_session_id) else {
            return false;
        };
        let parent_thread = parent.thread.clone();
        let parent_acp_thread = parent.acp_thread.clone();
        if !parent_thread
            .read(cx)
            .has_background_subagent(session_id, cx)
        {
            return false;
        }

        parent_thread.update(cx, |parent, cx| {
            parent.unregister_background_subagent(session_id, cx)
        });
        subagent
            .update(cx, |subagent, cx| subagent.stop_background_work(cx))
            .detach();
        let message = user_stopped_waiting_background_agent_message(session_id, &title);
        let agent = cx.weak_entity();
        let parent_thread = parent_thread.downgrade();
        cx.spawn(async move |_, cx| {
            deliver_message_when_idle(agent, parent_thread, parent_acp_thread, message, cx)
                .await
                .log_err();
        })
        .detach();
        true
    }

    pub fn models(&self) -> &LanguageModels {
        &self.models
    }

    fn get_or_create_project_state(
        &mut self,
        project: &Entity<Project>,
        cx: &mut Context<Self>,
    ) -> EntityId {
        let project_id = project.entity_id();
        if self.projects.contains_key(&project_id) {
            return project_id;
        }

        let project_context = cx.new(|_| ProjectContext::new(vec![]));
        self.register_project_with_initial_context(project.clone(), project_context, cx);
        if let Some(state) = self.projects.get_mut(&project_id) {
            state.project_context_needs_refresh.send(()).ok();
        }
        project_id
    }

    fn register_project_with_initial_context(
        &mut self,
        project: Entity<Project>,
        project_context: Entity<ProjectContext>,
        cx: &mut Context<Self>,
    ) {
        let project_id = project.entity_id();

        let context_server_store = project.read(cx).context_server_store();
        let context_server_registry =
            cx.new(|cx| ContextServerRegistry::new(context_server_store.clone(), cx));

        let mut subscriptions = vec![
            cx.subscribe(&project, Self::handle_project_event),
            cx.subscribe(
                &context_server_store,
                Self::handle_context_server_store_updated,
            ),
            cx.subscribe(
                &context_server_registry,
                Self::handle_context_server_registry_event,
            ),
        ];
        // When the user trusts a worktree (or revokes trust), project-local
        // skills become eligible (or ineligible) for loading. Trigger a
        // refresh so the catalog and slash-command list update without a
        // restart. This is unconditional — a `Trusted` event for any
        // worktree under any project is cheap to handle and keeps the
        // logic straightforward.
        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            subscriptions.push(
                cx.subscribe(&trusted_worktrees, move |this, _, _event, _cx| {
                    if let Some(state) = this.projects.get_mut(&project_id) {
                        state.project_context_needs_refresh.send(()).ok();
                    }
                }),
            );
        }

        let (project_context_needs_refresh_tx, project_context_needs_refresh_rx) =
            watch::channel(());

        self.projects.insert(
            project_id,
            ProjectState {
                project,
                project_context,
                skills: Arc::new(Vec::new()),
                skill_loading_issues: Vec::new(),
                project_context_needs_refresh: project_context_needs_refresh_tx,
                _maintain_project_context: cx.spawn(async move |this, cx| {
                    Self::maintain_project_context(
                        this,
                        project_id,
                        project_context_needs_refresh_rx,
                        cx,
                    )
                    .await
                }),
                context_server_registry,
                _subscriptions: subscriptions,
            },
        );
    }

    fn session_project_state(&self, session_id: &acp_v2::SessionId) -> Option<&ProjectState> {
        self.sessions
            .get(session_id)
            .and_then(|session| self.projects.get(&session.project_id))
    }

    async fn maintain_project_context(
        this: WeakEntity<Self>,
        project_id: EntityId,
        mut needs_refresh: watch::Receiver<()>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        while needs_refresh.changed().await.is_ok() {
            let task = this.update(cx, |this, cx| {
                let state = this
                    .projects
                    .get(&project_id)
                    .context("project state not found")?;
                anyhow::Ok(Self::build_project_context(
                    &state.project,
                    this.fs.clone(),
                    cx,
                ))
            })??;
            let (project_context, skills, skill_issue_data) = task.await;
            let skills = Arc::new(skills);
            let skill_loading_issues: Vec<SkillLoadingIssue> = skill_issue_data
                .into_iter()
                .map(|issue| SkillLoadingIssue {
                    project_id,
                    path: issue.path,
                    message: issue.message.into(),
                    kind: issue.kind,
                })
                .collect();
            this.update(cx, |this, cx| {
                // Only emit SkillLoadingIssuesUpdated when the issue list
                // actually changed. Refreshes happen frequently (prompt-store
                // updates, rules-file edits, worktree events, trust-state
                // changes), and re-emitting an unchanged list causes the UI
                // to redisplay issues the user has already dismissed.
                // Transitions from non-empty to empty still count as a change,
                // so subscribers continue to receive an empty list to clear
                // previously-displayed issues when they get resolved.
                let issues_changed = this
                    .projects
                    .get(&project_id)
                    .map(|state| state.skill_loading_issues != skill_loading_issues)
                    .unwrap_or(true);

                if let Some(state) = this.projects.get_mut(&project_id) {
                    state.skills = skills;
                    state.skill_loading_issues = skill_loading_issues.clone();
                    // Only push the new `ProjectContext` through if it
                    // differs from the current one. The system prompt is
                    // re-rendered from this on every turn, so an unchanged
                    // `ProjectContext` means a byte-identical system prompt
                    // and a continued hit on the model API's prompt cache.
                    // Refreshes fire on many events that don't actually
                    // change what the model sees (e.g. a SKILL.md body edit
                    // that leaves the catalog — name, description, location
                    // — untouched), so this check matters in practice.
                    state
                        .project_context
                        .update(cx, |current_project_context, cx| {
                            if *current_project_context != project_context {
                                *current_project_context = project_context;
                                cx.notify();
                            }
                        });
                }
                if issues_changed {
                    cx.emit(SkillLoadingIssuesUpdated {
                        project_id,
                        issues: skill_loading_issues,
                    });
                }
                // Skills appear in the slash-command list, so a change in
                // the loaded skills needs to be pushed out to active sessions.
                // This runs unconditionally because MCP prompts (also part of
                // the available commands) can change without affecting the
                // skill error list.
                this.update_available_commands_for_project(project_id, cx);
                this.publish_skill_index(cx);
            })?;
        }

        Ok(())
    }

    fn build_project_context(
        project: &Entity<Project>,
        fs: Arc<dyn Fs>,
        cx: &mut App,
    ) -> Task<(ProjectContext, Vec<Skill>, Vec<SkillLoadingIssueData>)> {
        let worktrees = project.read(cx).visible_worktrees(cx).collect::<Vec<_>>();
        let worktree_tasks = worktrees
            .iter()
            .map(|worktree| {
                Self::load_worktree_info_for_system_prompt(worktree.clone(), project.clone(), cx)
            })
            .collect::<Vec<_>>();

        // Load global skills
        let global_skills_task = if global_skills_are_remote(project.read(cx)) {
            load_remote_global_skills(project, cx)
        } else {
            let global_skills_dir = global_skills_dir();
            let global_skills_fs = fs.clone();
            cx.background_spawn(async move {
                load_skills_from_directory(
                    &global_skills_fs,
                    &global_skills_dir,
                    SkillSource::Global,
                )
                .await
            })
        };

        // Load project-local skills, but only from worktrees the user has
        // trusted. Skills in `.agents/skills/` ship with the project; a
        // freshly cloned untrusted repo can carry hostile descriptions or
        // bodies, so we keep them out of the catalog and the slash-command
        // list until trust is granted. The subscription in
        // `register_project_with_initial_context` triggers a context
        // refresh when a worktree's trust state changes, so newly trusted
        // worktrees pick up their skills without restarting.
        let trusted_worktrees = TrustedWorktrees::try_get_global(cx);
        let worktree_store = project.read(cx).worktree_store();
        let project_skills_task = {
            let project = project.clone();
            let trusted_worktrees = worktrees
                .iter()
                .filter_map(|worktree| {
                    let worktree_id = worktree.read(cx).id();
                    let is_trusted = trusted_worktrees.as_ref().is_none_or(|trusted_worktrees| {
                        trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                            trusted_worktrees.can_trust(&worktree_store, worktree_id, cx)
                        })
                    });
                    if !is_trusted {
                        return None;
                    }

                    let worktree_snapshot = worktree.read(cx);
                    let worktree_root_name: Arc<str> = worktree_snapshot.root_name_str().into();
                    let scan_complete = worktree_snapshot
                        .as_local()
                        .map(|local| local.scan_complete());
                    Some((
                        worktree.clone(),
                        worktree_id,
                        worktree_root_name,
                        scan_complete,
                    ))
                })
                .collect::<Vec<_>>();

            cx.spawn(async move |cx| {
                let mut project_skills_results = Vec::new();
                for (worktree, worktree_id, worktree_root_name, scan_complete) in trusted_worktrees
                {
                    if let Some(scan_complete) = scan_complete {
                        scan_complete.await;
                    }
                    if let Err(error) = expand_project_skills_directories(&worktree, cx).await {
                        project_skills_results.push(vec![Err(SkillLoadError {
                            path: PathBuf::from(project_skills_relative_path()),
                            message: format!("Failed to scan project skills: {}", error),
                        })]);
                        continue;
                    }

                    let skill_files = worktree.update(cx, |worktree, _cx| {
                        project_skill_files_from_worktree(worktree)
                    });
                    let source = SkillSource::ProjectLocal {
                        worktree_id: SkillScopeId(worktree_id.to_usize()),
                        worktree_root_name,
                    };

                    let mut worktree_results = Vec::new();
                    for skill_file in skill_files {
                        if skill_file.size > MAX_SKILL_FILE_SIZE as u64 {
                            worktree_results.push(Err(SkillLoadError {
                                path: skill_file.display_path.clone(),
                                message: format!(
                                    "SKILL.md file exceeds maximum size of {}KB",
                                    MAX_SKILL_FILE_SIZE / 1024
                                ),
                            }));
                            continue;
                        }

                        let buffer = match project
                            .update(cx, |project, cx| {
                                project.open_buffer(
                                    (worktree_id, skill_file.relative_path.clone()),
                                    cx,
                                )
                            })
                            .await
                        {
                            Ok(buffer) => buffer,
                            Err(error) => {
                                worktree_results.push(Err(SkillLoadError {
                                    path: skill_file.display_path.clone(),
                                    message: format!("Failed to read file: {}", error),
                                }));
                                continue;
                            }
                        };

                        let content = cx
                            .update(|cx| buffer.read(cx).as_text_snapshot().as_rope().to_string());

                        worktree_results.push(
                            parse_skill_frontmatter(
                                &skill_file.display_path,
                                &content,
                                source.clone(),
                            )
                            .map_err(|error| SkillLoadError {
                                path: skill_file.display_path,
                                message: error.to_string(),
                            }),
                        );
                    }
                    project_skills_results.push(worktree_results);
                }
                project_skills_results
            })
        };
        cx.spawn(async move |_cx| {
            let worktrees = future::join_all(worktree_tasks).await;

            let worktrees = worktrees
                .into_iter()
                .map(|(worktree, _rules_error)| {
                    // TODO: show error message
                    // if let Some(rules_error) = rules_error {
                    //     this.update(cx, |_, cx| cx.emit(rules_error)).ok();
                    // }
                    worktree
                })
                .collect::<Vec<_>>();

            // Load and combine skills. `combine_skills` deliberately
            // does NOT deduplicate — the autocomplete popup needs to
            // see every entry so users can disambiguate same-named
            // global vs. project-local skills via the source label.
            // Project-overrides-global is applied below, only for the
            // model-facing catalog.
            let global_skills = global_skills_task.await;
            let project_skills_results = project_skills_task.await;
            let (skills, skill_errors) =
                combine_skills(global_skills, project_skills_results.into_iter().flatten());
            let mut skill_issues = skill_errors
                .into_iter()
                .map(SkillLoadingIssueData::from_load_error)
                .collect::<Vec<_>>();
            for skill in &skills {
                skill_issues.extend(
                    skill
                        .load_warnings
                        .iter()
                        .map(|warning| SkillLoadingIssueData::from_load_warning(skill, warning)),
                );
            }

            // Apply project-overrides-global before catalog selection
            // so the model sees at most one entry per name. The full
            // `skills` list is still stored on `ProjectState` and used
            // by the autocomplete popup.
            let overridden = apply_skill_overrides(&skills);

            // Enforce the catalog size budget here so that skills which
            // don't fit produce an issue in the UI rather than being
            // silently swallowed by ProjectContext.
            let (catalog_skills, budget_issues) = select_catalog_skills(&overridden);
            skill_issues.extend(budget_issues);

            let project_context = ProjectContext::new(worktrees).with_skills(catalog_skills);
            (project_context, skills, skill_issues)
        })
    }

    fn load_worktree_info_for_system_prompt(
        worktree: Entity<Worktree>,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Task<(WorktreeContext, Option<RulesLoadingError>)> {
        let tree = worktree.read(cx);
        let root_name = tree.root_name_str().into();
        let abs_path = tree.abs_path();
        let scan_complete = tree.as_local().map(|local| local.scan_complete());

        let mut context = WorktreeContext {
            root_name,
            abs_path,
            rules_file: None,
        };

        cx.spawn(async move |cx| {
            if let Some(scan_complete) = scan_complete {
                scan_complete.await;
            }

            let rules_task = cx.update(|cx| Self::load_worktree_rules_file(worktree, project, cx));

            let (rules_file, rules_file_error) = match rules_task {
                Some(rules_task) => match rules_task.await {
                    Ok(rules_file) => (Some(rules_file), None),
                    Err(err) => (
                        None,
                        Some(RulesLoadingError {
                            message: format!("{err}").into(),
                        }),
                    ),
                },
                None => (None, None),
            };
            context.rules_file = rules_file;
            (context, rules_file_error)
        })
    }

    fn load_worktree_rules_file(
        worktree: Entity<Worktree>,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Option<Task<Result<RulesFileContext>>> {
        let worktree = worktree.read(cx);
        let worktree_id = worktree.id();
        let selected_rules_file = RULES_FILE_REL_PATHS
            .iter()
            .filter_map(|name| {
                worktree
                    .entry_for_path(name)
                    .filter(|entry| entry.is_file() && !entry.is_fifo)
                    .map(|entry| entry.path.clone())
            })
            .next();

        // Note that Cline supports `.clinerules` being a directory, but that is not currently
        // supported. This doesn't seem to occur often in GitHub repositories.
        selected_rules_file.map(|path_in_worktree| {
            let project_path = ProjectPath {
                worktree_id,
                path: path_in_worktree.clone(),
            };
            let buffer_task =
                project.update(cx, |project, cx| project.open_buffer(project_path, cx));
            let rope_task = cx.spawn(async move |cx| {
                let buffer = buffer_task.await?;
                let (project_entry_id, rope) = buffer.read_with(cx, |buffer, cx| {
                    let project_entry_id = buffer.entry_id(cx).context("buffer has no file")?;
                    anyhow::Ok((project_entry_id, buffer.as_rope().clone()))
                })?;
                anyhow::Ok((project_entry_id, rope))
            });
            // Build a string from the rope on a background thread.
            cx.background_spawn(async move {
                let (project_entry_id, rope) = rope_task.await?;
                anyhow::Ok(RulesFileContext {
                    path_in_worktree,
                    text: rope.to_string().trim().to_string(),
                    project_entry_id: project_entry_id.to_usize(),
                })
            })
        })
    }

    fn handle_thread_title_updated(
        &mut self,
        thread: Entity<Thread>,
        _: &TitleUpdated,
        cx: &mut Context<Self>,
    ) {
        let session_id = thread.read(cx).id();
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };

        let thread = thread.downgrade();
        let acp_thread = session.acp_thread.clone();
        cx.spawn(async move |_, cx| {
            let title = thread.read_with(cx, |thread, _| thread.title())?;
            if let Some(title) = title {
                let task =
                    acp_thread.update(cx, |acp_thread, cx| acp_thread.set_title(title, cx))?;
                task.await?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn handle_thread_token_usage_updated(
        &mut self,
        thread: Entity<Thread>,
        usage: &TokenUsageUpdated,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get(thread.read(cx).id()) else {
            return;
        };
        session
            .acp_thread
            .update(cx, |acp_thread, cx| {
                acp_thread.update_token_usage(usage.0.clone(), cx);
            })
            .ok();
    }

    fn handle_project_event(
        &mut self,
        project: Entity<Project>,
        event: &project::Event,
        _cx: &mut Context<Self>,
    ) {
        let project_id = project.entity_id();
        let Some(state) = self.projects.get_mut(&project_id) else {
            return;
        };
        match event {
            // Only visible worktrees change these paths. Opening a file outside
            // the project adds and removes an invisible worktree, which the
            // context doesn't include.
            project::Event::WorktreePathsChanged { .. } => {
                state.project_context_needs_refresh.send(()).ok();
            }
            project::Event::WorktreeUpdatedEntries(_, items) => {
                if items.iter().any(|(path, _, _)| {
                    let path_ref = path.as_ref();
                    RULES_FILE_REL_PATHS
                        .iter()
                        .any(|rules_path| path_ref == rules_path.as_ref())
                        || AGENTS_PREFIX
                            .as_ref()
                            .is_some_and(|prefix| path_ref.starts_with(prefix))
                }) {
                    state.project_context_needs_refresh.send(()).ok();
                }
            }
            project::Event::GlobalSkillsChanged => {
                state.project_context_needs_refresh.send(()).ok();
            }
            _ => {}
        }
    }

    fn handle_models_updated_event(
        &mut self,
        _registry: Entity<LanguageModelRegistry>,
        event: &language_model::Event,
        cx: &mut Context<Self>,
    ) {
        self.models.refresh_list(cx);

        let registry = LanguageModelRegistry::read_global(cx);
        let default_model = registry.default_model();
        let summarization_model = registry.thread_summary_model(cx);

        for session in self.sessions.values_mut() {
            session.thread.update(cx, |thread, cx| {
                thread.ensure_model(default_model.as_ref(), cx);
                if let language_model::Event::ProviderStateChanged(provider_id) = event {
                    thread.refresh_model(provider_id, cx);
                }

                if let Some(model) = summarization_model.clone() {
                    if thread.summarization_model().is_none()
                        || matches!(event, language_model::Event::ThreadSummaryModelChanged)
                    {
                        thread.set_summarization_model(Some(model), cx);
                    }
                }
            });
        }
    }

    fn handle_context_server_store_updated(
        &mut self,
        store: Entity<project::context_server_store::ContextServerStore>,
        _event: &project::context_server_store::ServerStatusChangedEvent,
        cx: &mut Context<Self>,
    ) {
        let project_id = self.projects.iter().find_map(|(id, state)| {
            if *state.context_server_registry.read(cx).server_store() == store {
                Some(*id)
            } else {
                None
            }
        });
        if let Some(project_id) = project_id {
            self.update_available_commands_for_project(project_id, cx);
        }
    }

    fn handle_context_server_registry_event(
        &mut self,
        registry: Entity<ContextServerRegistry>,
        event: &ContextServerRegistryEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            ContextServerRegistryEvent::ToolsChanged => {}
            ContextServerRegistryEvent::PromptsChanged => {
                let project_id = self.projects.iter().find_map(|(id, state)| {
                    if state.context_server_registry == registry {
                        Some(*id)
                    } else {
                        None
                    }
                });
                if let Some(project_id) = project_id {
                    self.update_available_commands_for_project(project_id, cx);
                }
            }
        }
    }

    fn publish_skill_index(&self, cx: &mut Context<Self>) {
        let mut global_skills = Vec::new();
        let mut remote_global_skills = HashMap::default();
        let mut project_groups: Vec<ProjectSkillGroup> = Vec::new();
        let mut seen_global = false;
        let mut has_local_project = false;

        for (project_id, state) in &self.projects {
            let mut project_remote_global_skills =
                global_skills_are_remote(state.project.read(cx)).then(Vec::new);
            has_local_project |= project_remote_global_skills.is_none();
            for skill in state.skills.iter() {
                match &skill.source {
                    SkillSource::BuiltIn => {}
                    SkillSource::Global => match &mut project_remote_global_skills {
                        Some(remote_skills) => remote_skills.push(skill.clone()),
                        None => {
                            if !seen_global {
                                global_skills.push(skill.clone());
                            }
                        }
                    },
                    SkillSource::ProjectLocal {
                        worktree_id,
                        worktree_root_name,
                    } => {
                        if let Some(group) = project_groups
                            .iter_mut()
                            .find(|g| g.worktree_id == *worktree_id)
                        {
                            group.skills.push(skill.clone());
                        } else {
                            project_groups.push(ProjectSkillGroup {
                                worktree_id: *worktree_id,
                                worktree_root_name: SharedString::from(worktree_root_name.clone()),
                                skills: vec![skill.clone()],
                            });
                        }
                    }
                }
            }
            if !global_skills.is_empty() {
                seen_global = true;
            }
            if let Some(remote_skills) = project_remote_global_skills {
                remote_global_skills.insert(*project_id, remote_skills);
            }
        }

        let index = cx.default_global::<SkillIndex>();
        // Each workspace has its own agent, so one with only remote projects
        // leaves this machine's global skills to the others.
        if has_local_project || self.projects.is_empty() {
            index.global_skills = global_skills;
        }
        index.remote_global_skills.extend(remote_global_skills);
        index.project_skills = project_groups;
    }

    fn update_available_commands_for_project(&self, project_id: EntityId, cx: &mut Context<Self>) {
        let available_commands =
            Self::build_available_commands_for_project(self.projects.get(&project_id), cx);
        for session in self.sessions.values() {
            if session.project_id != project_id {
                continue;
            }
            session
                .acp_thread
                .update(cx, |thread, cx| {
                    thread.update_available_commands(available_commands.clone(), cx);
                })
                .ok();
        }
    }

    fn build_available_commands_for_project(
        project_state: Option<&ProjectState>,
        cx: &App,
    ) -> Vec<acp_v2::AvailableCommand> {
        let Some(state) = project_state else {
            return Vec::new();
        };
        let compact_command = acp_v2::AvailableCommand::Command(
            acp_v2::Command::new(
                COMPACT_COMMAND_NAME,
                "Summarize the conversation so far to free up context",
            )
            .meta(acp_thread::meta_with_command_category(
                acp_thread::CommandCategory::Native,
            )),
        );

        let registry = state.context_server_registry.read(cx);

        // Reserve the built-in command name so a same-named MCP prompt is
        // force-prefixed (`/<server>.compact`) and stays reachable: an
        // unqualified `/compact` always routes to the native command.
        let ambiguous_prompt_names = ambiguous_mcp_prompt_names(
            [COMPACT_COMMAND_NAME],
            registry.prompts().map(|p| p.prompt.name.as_str()),
        );

        let mcp_commands = registry.prompts().flat_map(|context_server_prompt| {
            let prompt = &context_server_prompt.prompt;

            let should_prefix = ambiguous_prompt_names.contains(prompt.name.as_str());

            let name = if should_prefix {
                format!("{}.{}", context_server_prompt.server_id, prompt.name)
            } else {
                prompt.name.clone()
            };

            let mut command =
                acp_v2::Command::new(name, prompt.description.clone().unwrap_or_default()).meta(
                    acp_thread::meta_with_command_category(acp_thread::CommandCategory::Mcp),
                );

            match prompt.arguments.as_deref() {
                Some([arg]) => {
                    let hint = format!("<{}>", arg.name);

                    command = command.input(acp_v2::AvailableCommandInput::Text(
                        acp_v2::TextCommandInput::new(hint),
                    ));
                }
                Some([]) | None => {}
                Some(_) => {
                    // skip >1 argument commands since we don't support them yet
                    return None;
                }
            }

            Some(acp_v2::AvailableCommand::Command(command))
        });

        std::iter::once(compact_command)
            .chain(mcp_commands)
            .collect()
    }

    pub fn load_thread(
        &mut self,
        id: acp_v2::SessionId,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Thread>>> {
        let database_future = ThreadsDatabase::connect(cx);
        cx.spawn(async move |this, cx| {
            let database = database_future.await.map_err(|err| anyhow!(err))?;
            let db_thread = database
                .load_thread(id.clone())
                .await?
                .with_context(|| format!("no thread found with ID: {id:?}"))?;

            this.update(cx, |this, cx| {
                let project_id = this.get_or_create_project_state(&project, cx);
                let project_state = this
                    .projects
                    .get(&project_id)
                    .context("project state not found")?;
                let summarization_model =
                    LanguageModelRegistry::read_global(cx).thread_summary_model(cx);

                Ok(cx.new(|cx| {
                    let mut thread = Thread::from_db(
                        id.clone(),
                        db_thread,
                        project_state.project.clone(),
                        project_state.project_context.clone(),
                        project_state.context_server_registry.clone(),
                        this.templates.clone(),
                        cx,
                    );
                    thread.set_summarization_model(summarization_model, cx);
                    thread
                }))
            })?
        })
    }

    pub fn open_thread(
        &mut self,
        id: acp_v2::SessionId,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<AcpThread>>> {
        if let Some(session) = self.sessions.get(&id) {
            if let Some(acp_thread) = session.acp_thread.upgrade() {
                return Task::ready(Ok(acp_thread));
            }
            let acp_thread_id = session.acp_thread.entity_id();
            let draft_prompt = session.draft_prompt(cx);
            self.release_session(&id, acp_thread_id, draft_prompt, cx);
        }

        if let Some(pending) = self.pending_sessions.get(&id) {
            let task = pending.task.clone();
            return cx.background_spawn(async move { task.await.map_err(|err| anyhow!(err)) });
        }

        let task = self.load_thread(id.clone(), project.clone(), cx);
        let shared_task = cx
            .spawn({
                let id = id.clone();
                async move |this, cx| {
                    let thread = match task.await {
                        Ok(thread) => thread,
                        Err(err) => {
                            this.update(cx, |this, _cx| {
                                this.pending_sessions.remove(&id);
                            })
                            .ok();
                            return Err(Arc::new(err));
                        }
                    };
                    let acp_thread = this
                        .update(cx, |this, cx| {
                            let project_id = this.get_or_create_project_state(&project, cx);
                            this.pending_sessions.remove(&id);
                            this.register_session(thread.clone(), project_id, cx)
                        })
                        .map_err(Arc::new)?;
                    let events = thread.update(cx, |thread, cx| thread.replay(cx));
                    cx.update(|cx| {
                        NativeAgentConnection::handle_thread_events(
                            events,
                            acp_thread.downgrade(),
                            None,
                            cx,
                        )
                    })
                    .await
                    .map_err(Arc::new)?;
                    let outcomes = thread.read_with(cx, |thread, _| {
                        thread
                            .subagent_outcomes()
                            .iter()
                            .map(|outcome| {
                                (
                                    outcome.entry_count,
                                    acp_v2::StateUpdate::Idle(
                                        acp_v2::IdleStateUpdate::new()
                                            .stop_reason(outcome.stop_reason.clone()),
                                    ),
                                )
                            })
                            .collect::<Vec<_>>()
                    });
                    if !outcomes.is_empty() {
                        acp_thread
                            .update(cx, |acp_thread, cx| {
                                acp_thread.restore_subagent_outcomes(outcomes, cx)
                            })
                            .map_err(Arc::new)?;
                    }
                    Ok(acp_thread)
                }
            })
            .shared();
        self.pending_sessions.insert(
            id,
            PendingSession {
                task: shared_task.clone(),
            },
        );

        cx.background_spawn(async move { shared_task.await.map_err(|err| anyhow!(err)) })
    }

    pub fn thread_summary(
        &mut self,
        id: acp_v2::SessionId,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Task<Result<SharedString>> {
        let thread = self.open_thread(id.clone(), project, cx);
        cx.spawn(async move |this, cx| {
            let acp_thread = thread.await?;
            let result = this
                .update(cx, |this, cx| {
                    this.sessions
                        .get(&id)
                        .context("session released before summary")?
                        .thread
                        .update(cx, |thread, cx| anyhow::Ok(thread.summary(cx)))
                })??
                .await
                .context("Failed to generate summary")?;

            drop(acp_thread);
            Ok(result)
        })
    }

    fn release_session(
        &mut self,
        session_id: &acp_v2::SessionId,
        acp_thread_id: EntityId,
        draft_prompt: Option<Vec<acp_v2::ContentBlock>>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };
        if session.acp_thread.entity_id() != acp_thread_id {
            return;
        }

        session
            .thread
            .update(cx, |thread, cx| thread.cancel(cx))
            .detach();
        self.enqueue_save(session_id, draft_prompt, cx);
        let Some(session) = self.sessions.remove(session_id) else {
            return;
        };
        let project_id = session.project_id;
        session.save_worker.detach_and_log_err(cx);

        let has_remaining = self.sessions.values().any(|s| s.project_id == project_id);
        if !has_remaining {
            self.projects.remove(&project_id);
            cx.default_global::<SkillIndex>()
                .remote_global_skills
                .remove(&project_id);
            self.publish_skill_index(cx);
        }
    }

    fn save_thread(&mut self, thread: Entity<Thread>, cx: &mut Context<Self>) {
        let id = thread.read(cx).id().clone();
        let Some(session) = self.sessions.get(&id) else {
            return;
        };
        if session.can_skip_save_while_streaming(cx) {
            return;
        }
        let draft_prompt = session.draft_prompt(cx);
        self.enqueue_save(&id, draft_prompt, cx);
    }

    fn enqueue_save(
        &mut self,
        id: &acp_v2::SessionId,
        draft_prompt: Option<Vec<acp_v2::ContentBlock>>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get(id) else {
            return;
        };
        let Some((id, folder_paths, db_thread)) =
            self.thread_save_payload(session, draft_prompt, cx)
        else {
            return;
        };

        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session.last_streaming_save_key = Some(session.thread.read(cx).streaming_save_key());
        session.last_draft_prompt_revision = session.draft_prompt_revision(cx);
        *session.pending_save.lock() = Some(PendingThreadSave {
            folder_paths,
            db_thread,
        });
        session.save_wake.send(()).log_err();
    }

    async fn run_save_worker(
        id: acp_v2::SessionId,
        mut wake: watch::Receiver<()>,
        pending_save: Arc<Mutex<Option<PendingThreadSave>>>,
        database_future: Shared<Task<Result<Arc<ThreadsDatabase>, Arc<anyhow::Error>>>>,
        thread_store: Entity<ThreadStore>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        loop {
            let closed = wake.changed().await.is_err();
            let payload = pending_save.lock().take();
            if let Some(PendingThreadSave {
                folder_paths,
                db_thread,
            }) = payload
                && let Some(database) = database_future
                    .clone()
                    .await
                    .map_err(|err| anyhow!(err))
                    .log_err()
            {
                let db_thread = db_thread.await;
                database
                    .save_thread(id.clone(), db_thread, folder_paths)
                    .await
                    .log_err();
                thread_store.update(cx, |store, cx| store.reload(cx));
            }
            if closed {
                break;
            }
        }
        Ok(())
    }

    /// Builds everything needed to persist a session's thread content,
    /// capturing the current draft prompt from the ACP thread. Returns `None`
    /// if the thread is empty or its project state is gone.
    fn thread_save_payload(
        &self,
        session: &Session,
        draft_prompt: Option<Vec<acp_v2::ContentBlock>>,
        cx: &mut App,
    ) -> Option<(acp_v2::SessionId, PathList, Task<DbThread>)> {
        if session.thread.read(cx).is_empty() {
            return None;
        }
        let state = self.projects.get(&session.project_id)?;
        let folder_paths = PathList::new(
            &state
                .project
                .read(cx)
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                .collect::<Vec<_>>(),
        );
        let id = session.thread.read(cx).id().clone();
        let db_thread = session.thread.update(cx, |thread, cx| {
            thread.set_draft_prompt(draft_prompt);
            thread.to_db(cx)
        });
        Some((id, folder_paths, db_thread))
    }

    /// Commits every non-empty thread's content on shutdown so the async
    /// `save_thread` losing the race can't leave metadata without content.
    fn flush_threads_on_quit(
        &mut self,
        cx: &mut Context<Self>,
    ) -> impl Future<Output = ()> + use<> {
        let database_future = ThreadsDatabase::connect(cx);

        let mut saves = Vec::new();
        for session in self.sessions.values() {
            let draft_prompt = session.draft_prompt(cx);
            saves.extend(self.thread_save_payload(session, draft_prompt, cx));
        }

        async move {
            let Some(database) = database_future.await.map_err(|err| anyhow!(err)).log_err() else {
                return;
            };
            // All quit observers share `gpui::SHUTDOWN_TIMEOUT`, so run the
            // saves concurrently instead of one at a time.
            future::join_all(saves.into_iter().map(|(id, folder_paths, db_thread)| {
                let database = database.clone();
                async move {
                    let db_thread = db_thread.await;
                    database
                        .save_thread(id, db_thread, folder_paths)
                        .await
                        .log_err();
                }
            }))
            .await;
        }
    }

    fn mark_execution_history_prepared(&mut self, session_id: &acp_v2::SessionId) -> Result<()> {
        let execution = self
            .sessions
            .get_mut(session_id)
            .and_then(|session| session.execution.as_mut())
            .context("Native execution not found")?;
        if !matches!(execution.retry_action, Some(NativeRetryAction::Compact)) {
            execution.retry_action = None;
        }
        Ok(())
    }

    fn set_execution_retry_action(
        &mut self,
        session_id: &acp_v2::SessionId,
        retry_action: NativeRetryAction,
    ) -> Result<()> {
        let execution = self
            .sessions
            .get_mut(session_id)
            .and_then(|session| session.execution.as_mut())
            .context("Native execution not found")?;
        execution.retry_action = Some(retry_action);
        Ok(())
    }

    fn send_mcp_prompt(
        &mut self,
        client_user_message_id: ClientUserMessageId,
        session_id: acp_v2::SessionId,
        prompt_name: String,
        server_id: ContextServerId,
        arguments: HashMap<String, String>,
        original_content: Vec<acp_v2::ContentBlock>,
        cx: &mut Context<Self>,
    ) -> Task<Result<acp_v2::StopReason>> {
        if let Err(error) = self.set_execution_retry_action(
            &session_id,
            NativeRetryAction::Mcp {
                prompt_name: prompt_name.clone(),
                server_id: server_id.clone(),
                arguments: arguments.clone(),
                content: original_content.clone(),
            },
        ) {
            return Task::ready(Err(error));
        }
        let Some(state) = self.session_project_state(&session_id) else {
            return Task::ready(Err(anyhow!("Project state not found for session")));
        };
        let server_store = state
            .context_server_registry
            .read(cx)
            .server_store()
            .clone();
        let path_style = state.project.read(cx).path_style(cx);

        cx.spawn(async move |this, cx| {
            let prompt =
                crate::get_prompt(&server_store, &server_id, &prompt_name, arguments, cx).await?;

            let (acp_thread, thread) = this.update(cx, |this, _cx| {
                let session = this
                    .sessions
                    .get(&session_id)
                    .context("Failed to get session")?;
                anyhow::Ok((session.acp_thread.clone(), session.thread.clone()))
            })??;

            let mut last_is_user = true;
            thread.update(cx, |thread, cx| {
                thread.push_acp_user_block(
                    client_user_message_id,
                    original_content.into_iter().skip(1),
                    path_style,
                    cx,
                )
            })?;

            for message in prompt.messages {
                let context_server::types::PromptMessage { role, content } = message;
                let block = mcp_message_content_to_acp_content_block(content);
                let display_block = block.clone();

                match role {
                    context_server::types::Role::User => {
                        let id = ClientUserMessageId::new();
                        thread.update(cx, |thread, cx| {
                            thread.push_acp_user_block(id.clone(), [block], path_style, cx)
                        })?;

                        acp_thread.update(cx, |acp_thread, cx| {
                            acp_thread.push_user_content_block_with_indent(
                                Some(id),
                                display_block,
                                true,
                                cx,
                            );
                        })?;
                    }
                    context_server::types::Role::Assistant => {
                        acp_thread.update(cx, |acp_thread, cx| {
                            acp_thread.push_assistant_content_block_with_indent(
                                display_block,
                                false,
                                true,
                                cx,
                            );
                        })?;

                        thread.update(cx, |thread, cx| thread.push_acp_agent_block(block, cx))?;
                    }
                }

                last_is_user = role == context_server::types::Role::User;
            }

            this.update(cx, |this, _cx| {
                this.mark_execution_history_prepared(&session_id)
            })??;
            let response_stream = thread.update(cx, |thread, cx| {
                if last_is_user {
                    thread.send_existing(cx)
                } else {
                    // Resume if MCP prompt did not end with a user message
                    thread.resume(cx)
                }
            })?;

            let connection = Some(this.clone());
            cx.update(|cx| {
                NativeAgentConnection::handle_thread_events(
                    response_stream,
                    acp_thread,
                    connection,
                    cx,
                )
            })
            .await
        })
    }

    /// Run a summary-based context compaction in response to the built-in
    /// `/compact` slash command.
    fn send_compact_command(
        &self,
        client_user_message_id: ClientUserMessageId,
        session_id: acp_v2::SessionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<acp_v2::StopReason>> {
        cx.spawn(async move |this, cx| {
            let (acp_thread, thread) = this.update(cx, |this, _cx| {
                let session = this
                    .sessions
                    .get(&session_id)
                    .context("Failed to get session")?;
                anyhow::Ok((session.acp_thread.clone(), session.thread.clone()))
            })??;

            let response_stream =
                thread.update(cx, |thread, cx| thread.compact(client_user_message_id, cx))?;
            acp_thread.update(cx, |acp_thread, cx| {
                acp_thread.update_token_usage(None, cx);
            })?;

            let connection = Some(this.clone());
            cx.update(|cx| {
                NativeAgentConnection::handle_thread_events(
                    response_stream,
                    acp_thread,
                    connection,
                    cx,
                )
            })
            .await
        })
    }

    /// Activate a skill in response to a `/skill-name` slash command. The
    /// skill body is wrapped in the same `<skill_content>` envelope the
    /// model-driven `skill` tool uses, so the conversation looks the same
    /// regardless of who initiated the load. Any text the user typed after
    /// the command on the same line — plus any additional content blocks
    /// they attached (file mentions, etc.) — is appended to the same user
    /// message after the skill envelope, so the model sees the skill
    /// instructions followed by the user's request.
    fn send_skill_invocation(
        &mut self,
        client_user_message_id: ClientUserMessageId,
        session_id: acp_v2::SessionId,
        skill: Skill,
        original_content: Vec<acp_v2::ContentBlock>,
        cx: &mut Context<Self>,
    ) -> Task<Result<acp_v2::StopReason>> {
        if let Err(error) = self.set_execution_retry_action(
            &session_id,
            NativeRetryAction::Skill {
                skill: skill.clone(),
                content: original_content.clone(),
            },
        ) {
            return Task::ready(Err(error));
        }
        let Some(state) = self.session_project_state(&session_id) else {
            return Task::ready(Err(anyhow!("Project state not found for session")));
        };
        let path_style = state.project.read(cx).path_style(cx);
        let read_skill_body =
            skill_body_resolver_for_project(state.project.clone(), self.fs.clone());

        cx.spawn(async move |this, cx| {
            let (acp_thread, thread) = this.update(cx, |this, _cx| {
                let session = this
                    .sessions
                    .get(&session_id)
                    .context("Failed to get session")?;
                anyhow::Ok((session.acp_thread.clone(), session.thread.clone()))
            })??;

            // Build the model-context message: skill envelope first, then
            // anything the user wrote after the slash command. The first
            // text block has its leading `/cmd` stripped so the literal
            // command name isn't echoed into the model's context, but any
            // text the user typed after it on the same line is preserved
            // verbatim and appended after the envelope.
            //
            // Read the body on demand here — bodies live on disk between
            // materializations to keep memory cost O(total frontmatter)
            // rather than O(total file size).
            let body = if let Some(embedded) = skill.embedded_body {
                embedded.to_string()
            } else {
                read_skill_body(skill.clone(), cx).await.with_context(|| {
                    format!(
                        "Failed to read skill body from {}",
                        skill.skill_file_path.display()
                    )
                })?
            };
            let envelope = crate::tools::render_skill_envelope(&skill, &body);
            let envelope_block = acp_v2::ContentBlock::Text(acp_v2::TextContent::new(envelope));

            let mut user_blocks = original_content;
            if let Some(acp_v2::ContentBlock::Text(text_content)) = user_blocks.first_mut() {
                let stripped = strip_slash_command_prefix(&text_content.text);
                if stripped.trim().is_empty() {
                    user_blocks.remove(0);
                } else {
                    text_content.text = stripped;
                }
            }

            // UI: show the rendered envelope as a sibling user message so
            // the user can see what context was loaded for the skill. The
            // user's own typed message is already rendered by the normal
            // prompt flow, so we don't push it to the UI again here.
            let injected_id = acp_thread::ClientUserMessageId::new();
            let display_block = envelope_block.clone();
            acp_thread.update(cx, |acp_thread, cx| {
                acp_thread.push_user_content_block_with_indent(
                    Some(injected_id),
                    display_block,
                    true,
                    cx,
                );
            })?;

            // Model context: a single user message containing the skill
            // envelope followed by the user's appended content.
            let mut combined = Vec::with_capacity(user_blocks.len() + 1);
            combined.push(envelope_block);
            combined.extend(user_blocks);

            thread.update(cx, |thread, cx| {
                thread.push_acp_user_block(client_user_message_id, combined, path_style, cx)
            })?;

            this.update(cx, |this, _cx| {
                this.mark_execution_history_prepared(&session_id)
            })??;
            let response_stream = thread.update(cx, |thread, cx| thread.send_existing(cx))?;

            let connection = Some(this.clone());
            cx.update(|cx| {
                NativeAgentConnection::handle_thread_events(
                    response_stream,
                    acp_thread,
                    connection,
                    cx,
                )
            })
            .await
        })
    }
}

/// Wrapper struct that implements the AgentConnection trait
#[derive(Clone)]
pub struct NativeAgentConnection(pub Entity<NativeAgent>);

impl NativeAgentConnection {
    pub fn thread(&self, session_id: &acp_v2::SessionId, cx: &App) -> Option<Entity<Thread>> {
        self.0
            .read(cx)
            .sessions
            .get(session_id)
            .map(|session| session.thread.clone())
    }

    /// Stops, for the user, a subagent that is idle but still works for the agent
    /// that started it, waiting for work it left in the background. Cancelling
    /// finds no turn to stop there. Returns whether the subagent was waiting.
    pub fn stop_waiting_subagent(&self, session_id: &acp_v2::SessionId, cx: &mut App) -> bool {
        self.0
            .update(cx, |agent, cx| agent.stop_waiting_subagent(session_id, cx))
    }

    /// Forwards to [`NativeAgent::ensure_skills_scan_started`]. The
    /// agent panel calls this from its three user-interaction trigger
    /// points (input box focus, slash-autocomplete invocation, and
    /// conversation submit) so that the skills directory is observed
    /// only when the user is actually engaging with the panel.
    pub fn ensure_skills_scan_started(&self, cx: &mut App) {
        self.0
            .update(cx, |agent, cx| agent.ensure_skills_scan_started(cx));
    }

    pub fn refresh_skills_for_project(&self, project: Entity<Project>, cx: &mut App) {
        self.0.update(cx, |agent, cx| {
            let project_id = agent.get_or_create_project_state(&project, cx);
            agent.ensure_skills_scan_started(cx);
            if let Some(state) = agent.projects.get_mut(&project_id) {
                state.project_context_needs_refresh.send(()).ok();
            }
        });
    }

    pub fn available_skills(
        &self,
        session_id: &acp_v2::SessionId,
        cx: &App,
    ) -> Vec<NativeAvailableSkill> {
        self.0
            .read(cx)
            .session_project_state(session_id)
            .map(|state| {
                state
                    .skills
                    .iter()
                    .map(NativeAvailableSkill::from)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn load_thread(
        &self,
        id: acp_v2::SessionId,
        project: Entity<Project>,
        cx: &mut App,
    ) -> Task<Result<Entity<Thread>>> {
        self.0
            .update(cx, |this, cx| this.load_thread(id, project, cx))
    }

    pub fn send_and_wait_for_completion(
        &self,
        thread: Entity<AcpThread>,
        content: Vec<acp_v2::ContentBlock>,
        cx: &mut App,
    ) -> Task<Result<acp_v2::StopReason>> {
        let session_id = thread.read(cx).session_id().clone();
        let (receipt, completion) = self.submit_native(session_id, Some(content.clone()), cx);
        let submission =
            thread.update(cx, |thread, cx| thread.submit_receipt(content, receipt, cx));
        cx.spawn(async move |_cx| {
            if submission.await?.is_none() {
                return Ok(acp_v2::StopReason::Cancelled);
            }
            completion.await?.map_err(|error| anyhow!("{error:#}"))
        })
    }

    fn submit_native(
        &self,
        session_id: acp_v2::SessionId,
        content: Option<Vec<acp_v2::ContentBlock>>,
        cx: &mut App,
    ) -> (Task<Result<acp_v2::PromptResponse>>, NativeCompletion) {
        let (completion_sender, completion_receiver) = oneshot::channel();
        let completion = completion_receiver.shared();
        if let Some(content) = &content
            && let Err(error) = acp_thread::AgentConnection::validate_prompt_content(self, content)
        {
            return (Task::ready(Err(error)), completion);
        }

        // Subscribe before spawning so cancellation also fences receipts that
        // have not yet been polled. A later submission gets a fresh subscription.
        let Some(mut cancellation) = self
            .0
            .read(cx)
            .sessions
            .get(&session_id)
            .map(|session| session.pending_cancellation.receiver())
        else {
            return (Task::ready(Err(anyhow!("Session not found"))), completion);
        };
        let agent = self.0.downgrade();
        let driver_completion = completion.clone();
        let receipt = cx.spawn(async move |cx| {
            let acceptance = async move {
                // Recheck after each wait: another queued submission may have accepted
                // a successor while this one was waiting for the previous driver.
                loop {
                    let previous = agent.update(cx, |agent, _cx| -> Result<_> {
                        let session = agent
                            .sessions
                            .get_mut(&session_id)
                            .context("Session not found")?;
                        let Some(execution) = &mut session.execution else {
                            return Ok(None);
                        };
                        if execution.completion.peek().is_some() {
                            return Ok(None);
                        }
                        if let Some(sender) = execution.cancellation.take()
                            && sender
                                .send(NativeCancellation::InterruptedByFollowUp)
                                .is_err()
                        {
                            log::debug!("Native execution already completed");
                        }
                        Ok(Some(execution.completion.clone()))
                    })??;
                    let Some(previous) = previous else {
                        break;
                    };
                    if let Err(error) = previous
                        .await
                        .context("Previous native execution was released")?
                    {
                        log::debug!("Previous native execution failed: {error:#}");
                    }
                }

                cx.update(|cx| -> Result<_> {
                    let (acp_thread, thread, previous_execution) =
                        agent.read_with(cx, |agent, _cx| {
                            let session = agent
                                .sessions
                                .get(&session_id)
                                .context("Session not found")?;
                            Ok::<_, anyhow::Error>((
                                session
                                    .acp_thread
                                    .upgrade()
                                    .context("Session was released")?,
                                session.thread.clone(),
                                session.execution.as_ref().map(|execution| {
                                    (execution.message_id.clone(), execution.retry_action.clone())
                                }),
                            ))
                        })??;
                    let (message_id, retry_action) = if let Some(content) = content {
                        let message_id = ClientUserMessageId::new();
                        let retry_action = agent.read_with(cx, |agent, cx| {
                            let project_state = agent
                                .session_project_state(&session_id)
                                .context("Project state not found for session")?;
                            anyhow::Ok(NativeRetryAction::for_prompt(
                                content.clone(),
                                project_state,
                                cx,
                            ))
                        })??;
                        let source = if matches!(retry_action, NativeRetryAction::Compact) {
                            Vec::new()
                        } else {
                            content
                        };
                        let path_style = thread.read(cx).project().read(cx).path_style(cx);
                        thread.update(cx, |thread, cx| {
                            thread.prepare_local_turn(cx);
                            // The receipt needs a retained rewind target, but a command
                            // must not enter provider history until preparation succeeds.
                            let history_content = match &retry_action {
                                NativeRetryAction::Prompt(content) => content.clone(),
                                _ => Vec::new(),
                            };
                            thread.push_acp_user_block(
                                message_id.clone(),
                                history_content,
                                path_style,
                                cx,
                            )
                        })?;
                        acp_thread.update(cx, |thread, cx| {
                            thread.upsert_local_user_message(message_id.clone(), source, cx)
                        })?;
                        (message_id, Some(retry_action))
                    } else {
                        let previous_execution = previous_execution
                            .filter(|(id, _retry_action)| thread.read(cx).has_user_message(id));
                        let message_id = previous_execution
                            .as_ref()
                            .map(|(id, _retry_action)| id.clone())
                            .or_else(|| thread.read(cx).last_user_message_id())
                            .context("No user message to retry")?;
                        let retry_action =
                            previous_execution.and_then(|(_id, retry_action)| retry_action);
                        thread.update(cx, |thread, cx| thread.prepare_local_turn(cx));
                        (message_id, retry_action)
                    };
                    let (cancellation_sender, cancellation_receiver) = oneshot::channel();
                    let driver = Self::drive_execution(
                        agent.clone(),
                        session_id.clone(),
                        thread,
                        acp_thread.downgrade(),
                        message_id.clone(),
                        retry_action.clone(),
                        cancellation_receiver,
                        completion_sender,
                        cx,
                    );
                    agent.update(cx, |agent, _cx| -> Result<()> {
                        let session = agent
                            .sessions
                            .get_mut(&session_id)
                            .context("Session not found")?;
                        session.execution = Some(NativeExecution {
                            _driver: driver,
                            message_id: message_id.clone(),
                            retry_action,
                            cancellation: Some(cancellation_sender),
                            completion: driver_completion,
                        });
                        Ok(())
                    })??;
                    acp_thread.update(cx, |thread, cx| {
                        thread.update_session_state(
                            acp_v2::StateUpdate::Running(acp_v2::RunningStateUpdate::new()),
                            cx,
                        )
                    })?;
                    Ok(acp_v2::PromptResponse::new(message_id.message_id()))
                })
            };
            futures::pin_mut!(acceptance);
            futures::select_biased! {
                cancelled = cancellation.changed().fuse() => {
                    cancelled.context("Session was released")?;
                    Err(acp_thread::SubmissionCancelled.into())
                },
                response = acceptance.fuse() => response,
            }
        });
        (receipt, completion)
    }

    fn drive_execution(
        agent: WeakEntity<NativeAgent>,
        session_id: acp_v2::SessionId,
        thread: Entity<Thread>,
        acp_thread: WeakEntity<AcpThread>,
        message_id: ClientUserMessageId,
        retry_action: Option<NativeRetryAction>,
        cancellation: oneshot::Receiver<NativeCancellation>,
        completion: oneshot::Sender<std::result::Result<acp_v2::StopReason, Arc<anyhow::Error>>>,
        cx: &App,
    ) -> Task<()> {
        cx.spawn(async move |cx| {
            let execution = cx.spawn({
                let agent = agent.clone();
                async move |cx| {
                    let task = cx.update(|cx| -> Result<_> {
                        let connection = NativeAgentConnection(
                            agent.upgrade().context("Native agent was released")?,
                        );
                        Ok(connection.execute_retry_action(session_id, message_id, retry_action, cx))
                    })?;
                    task.await
                }
            });
            let mut execution = execution.fuse();
            let result = futures::select_biased! {
                cancellation = cancellation.fuse() => {
                    let cancellation = cancellation.unwrap_or(NativeCancellation::Cancelled);
                    let model_started = !thread.read_with(cx, |thread, _cx| thread.is_turn_complete());
                    // Tools may ignore cancellation. Their native cleanup must not
                    // delay the bridge's Stop event or the next accepted prompt.
                    thread.update(cx, |thread, cx| thread.cancel(cx)).detach();
                    if model_started {
                        // Drain cancellation updates (including compaction terminalization)
                        // before publishing Idle or allowing another submission to insert.
                        if let Err(error) = execution.await {
                            log::debug!("Native cancellation drain: {error:#}");
                        }
                    } else {
                        drop(execution);
                    }
                    acp_thread.update(cx, |thread, cx| {
                        thread.cancel_local_actions(match cancellation {
                            NativeCancellation::InterruptedByFollowUp =>
                                acp_thread::RequestPermissionOutcome::InterruptedByFollowUp,
                            NativeCancellation::Cancelled =>
                                acp_thread::RequestPermissionOutcome::Cancelled,
                        }, cx);
                    }).log_err();
                    Ok(acp_v2::StopReason::Cancelled)
                },
                result = execution => result,
            };
            if result.is_err() {
                acp_thread.update(cx, |thread, cx| {
                    thread.cancel_local_actions(acp_thread::RequestPermissionOutcome::Cancelled, cx);
                }).log_err();
                thread.update(cx, |thread, cx| thread.cancel(cx)).detach();
            }
            // A subagent's run can span several turns, and reports its outcome once
            // the last of them ends. One of its turns ending is not that outcome.
            let in_subagent_run = thread.read_with(cx, |thread, _| thread.has_subagent_run());
            let result = match result {
                Ok(reason) => acp_thread
                    .update(cx, |thread, cx| thread.finish_local_turn(reason.clone(), cx))
                    .and_then(|()| {
                        acp_thread.update(cx, |thread, cx| {
                            let idle = acp_v2::StateUpdate::Idle(
                                acp_v2::IdleStateUpdate::new().stop_reason(reason.clone()),
                            );
                            if in_subagent_run {
                                thread.update_turn_state(idle, cx)
                            } else {
                                thread.update_session_state(idle, cx)
                            }
                        })
                    })
                    .and_then(|result| result)
                    .map(|()| reason),
                Err(error) => {
                    if let Err(finish_error) = acp_thread.update(cx, |thread, cx| {
                        thread.finish_local_turn(acp_v2::ErrorStopReason::new().into(), cx)
                    }) {
                        log::error!("Native error cleanup: {finish_error:#}");
                    }
                    Err(error)
                }
            };
            let result = match result {
                Ok(reason) => Ok(reason),
                Err(error) => {
                    let error = Arc::new(error);
                    acp_thread.update(cx, |thread, cx| {
                        thread.report_local_execution_error(error.clone(), cx)
                    }).and_then(|result| result).log_err();
                    Err(error)
                }
            };
            // Save a subagent's outcome on its thread too, so reopening it shows the latest
            // run, including a retry from the subagent's own view. When the parent's tool
            // call drives the run, `NativeSubagentHandle::send` replaces this with its verdict.
            if thread.read_with(cx, |thread, _| thread.is_subagent()) {
                let outcome = acp_thread
                    .read_with(cx, |acp_thread, _| match acp_thread.foreground_state() {
                        Some(acp_v2::StateUpdate::Idle(idle)) => Some(SubagentOutcome {
                            entry_count: acp_thread.entries().len(),
                            stop_reason: idle.stop_reason.clone()?,
                        }),
                        _ => None,
                    })
                    .ok()
                    .flatten();
                if let Some(outcome) = outcome {
                    thread.update(cx, |thread, cx| thread.record_subagent_outcome(outcome, cx));
                }
            }
            if completion.send(result).is_err() {
                log::debug!("Native completion observer was dropped");
            }
        })
    }

    fn run_turn(
        &self,
        session_id: acp_v2::SessionId,
        cx: &mut App,
        f: impl 'static
        + FnOnce(Entity<Thread>, &mut App) -> Result<mpsc::UnboundedReceiver<Result<ThreadEvent>>>,
    ) -> Task<Result<acp_v2::StopReason>> {
        let Some((thread, acp_thread)) = self.0.update(cx, |agent, _cx| {
            let session = agent.sessions.get(&session_id)?;
            Some((session.thread.clone(), session.acp_thread.clone()))
        }) else {
            log::error!("Session not found in run_turn: {}", session_id);
            return Task::ready(Err(anyhow!("Session not found")));
        };
        log::debug!("Found session for: {}", session_id);

        let response_stream = match f(thread, cx) {
            Ok(stream) => stream,
            Err(err) => return Task::ready(Err(err)),
        };
        Self::handle_thread_events(response_stream, acp_thread, Some(self.0.downgrade()), cx)
    }

    fn handle_thread_events(
        mut events: mpsc::UnboundedReceiver<Result<ThreadEvent>>,
        acp_thread: WeakEntity<AcpThread>,
        connection: Option<WeakEntity<NativeAgent>>,
        cx: &App,
    ) -> Task<Result<acp_v2::StopReason>> {
        cx.spawn(async move |cx| {
            // Handle response stream and forward to session.acp_thread
            while let Some(result) = events.next().await {
                match result {
                    Ok(event) => {
                        log::trace!("Received completion event: {:?}", event);

                        match event {
                            ThreadEvent::UserMessage(message) => {
                                let content = message.content.iter().cloned()
                                    .map(acp_v2::ContentBlock::from)
                                    .collect::<Vec<_>>();
                                acp_thread.update(cx, |thread, cx| {
                                    thread.upsert_local_user_message(message.id, content, cx)
                                })??;
                            }
                            ThreadEvent::AgentText(text) => {
                                acp_thread.update(cx, |thread, cx| {
                                    thread.push_assistant_content_block(text.into(), false, cx)
                                })?;
                            }
                            ThreadEvent::AgentThinking(text) => {
                                acp_thread.update(cx, |thread, cx| {
                                    thread.push_assistant_content_block(text.into(), true, cx)
                                })?;
                            }
                            ThreadEvent::ToolCallAuthorization(ToolCallAuthorization {
                                tool_call,
                                options,
                                response,
                                context: _,
                                kind,
                            }) => {
                                let outcome_task = acp_thread.update(cx, |thread, cx| {
                                    thread.request_tool_call_update_authorization(
                                        tool_call, options, kind, cx,
                                    )
                                })??;
                                cx.background_spawn(async move {
                                    let outcome = match outcome_task.await {
                                        acp_thread::RequestPermissionOutcome::Selected(outcome) => outcome,
                                        acp_thread::RequestPermissionOutcome::InterruptedByFollowUp => {
                                            acp_thread::SelectedPermissionOutcome::new(
                                                acp_v2::PermissionOptionId::new(
                                                    FOLLOW_UP_PERMISSION_DENIED_OPTION_ID,
                                                ),
                                                acp_v2::PermissionOptionKind::RejectOnce,
                                            )
                                        }
                                        acp_thread::RequestPermissionOutcome::Cancelled => return,
                                    };
                                    response
                                        .send(outcome)
                                        .map_err(|_| anyhow!("authorization receiver was dropped"))
                                        .log_err();
                                })
                                .detach();
                            }
                            ThreadEvent::ToolCallAuthorizationResolved {
                                tool_call_id,
                                outcome,
                            } => {
                                acp_thread.update(cx, |thread, cx| {
                                    thread.authorize_tool_call(tool_call_id, outcome, cx);
                                })?;
                            }
                            ThreadEvent::Elicitation(ElicitationRequest {
                                tool_call_id,
                                message,
                                schema,
                                response,
                            }) => {
                                let request_result = acp_thread.update(cx, |thread, cx| {
                                    let scope = acp_v2::ElicitationSessionScope::new(
                                        thread.session_id().clone(),
                                    )
                                    .tool_call_id(tool_call_id);
                                    let request = acp_v2::CreateElicitationRequest::new(
                                        acp_v2::ElicitationFormMode::new(scope, schema),
                                        message,
                                    );
                                    thread.request_elicitation(request, cx)
                                })?;
                                match request_result {
                                    Ok(response_task) => {
                                        cx.background_spawn(async move {
                                            let elicitation_response = response_task.await;
                                            response
                                                .send(elicitation_response)
                                                .map_err(|_| {
                                                    anyhow!("elicitation receiver was dropped")
                                                })
                                                .log_err();
                                        })
                                        .detach();
                                    }
                                    Err(error) => {
                                        log::error!("Failed to request elicitation: {error:?}");
                                        // Resolve the tool's pending request so it
                                        // doesn't hang waiting on a form that will
                                        // never render.
                                        response
                                            .send(acp_v2::CreateElicitationResponse::new(
                                                acp_v2::ElicitationAction::Cancel,
                                            ))
                                            .ok();
                                    }
                                }
                            }
                            ThreadEvent::ToolCallUpdate(update) => {
                                acp_thread.update(cx, |thread, cx| {
                                    thread.update_tool_call(update, cx)
                                })??;
                            }
                            ThreadEvent::Retry(status) => {
                                if acp_thread::refusal_fallback_model_from_meta(&status.meta)
                                    .is_some()
                                {
                                    if let Some(connection) = &connection {
                                        cx.update(|cx| {
                                            connection.update(cx, |agent, _| {
                                                agent.models.notify_model_selection_changed();
                                            }).log_err();
                                        });
                                    }
                                }
                                acp_thread.update(cx, |thread, cx| {
                                    thread.update_retry_status(status, cx)
                                })?;
                            }
                            ThreadEvent::ContextCompaction(compaction) => {
                                acp_thread.update(cx, |thread, cx| {
                                    thread.push_context_compaction(compaction, cx);
                                })?;
                            }
                            ThreadEvent::ContextCompactionUpdate(update) => {
                                acp_thread.update(cx, |thread, cx| {
                                    thread.update_context_compaction(update, cx);
                                })?;
                            }
                            ThreadEvent::Stop(stop_reason) => {
                                log::debug!("Assistant message complete: {:?}", stop_reason);
                                return Ok(stop_reason);
                            }
                        }
                    }
                    Err(e) => {
                        log::error!("Error in model response stream: {:?}", e);
                        return Err(e);
                    }
                }
            }

            log::debug!("Response stream completed");
            anyhow::Ok(acp_v2::StopReason::EndTurn)
        })
    }
}

struct Command<'a> {
    prompt_name: &'a str,
    arg_value: &'a str,
    /// MCP server prefix from `/<server>.<prompt>` syntax. Mutually
    /// exclusive with `skill_scope` — the two grammars use different
    /// delimiters (`.` for MCP, `:` for skill scopes) so they can't
    /// collide.
    explicit_server_id: Option<&'a str>,
    /// Skill scope qualifier from `/<scope>:<name>` syntax, where
    /// `<scope>` is either the literal `global` or a worktree root
    /// name. The `:` separator namespaces these against MCP server
    /// prefixes (which use `.`) so an MCP server literally named
    /// `global` or named after a worktree still parses unambiguously.
    skill_scope: Option<&'a str>,
}

impl<'a> Command<'a> {
    fn is_unqualified(&self, prompt_name: &str) -> bool {
        self.prompt_name == prompt_name
            && self.explicit_server_id.is_none()
            && self.skill_scope.is_none()
    }

    fn parse(prompt: &'a [acp_v2::ContentBlock]) -> Option<Self> {
        let acp_v2::ContentBlock::Text(text_content) = prompt.first()? else {
            return None;
        };
        let text = text_content.text.trim();
        let command = text.strip_prefix('/')?;
        let (command, arg_value) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));

        // Skill scope qualifier: `/<scope>:<name>`. Checked before the
        // MCP `.` grammar because `:` and `.` are different delimiters
        // — the two namespaces can't collide. Skill names are
        // restricted to `[a-z0-9-]+` (no colons), so the LAST `:` is
        // always the scope/name boundary; using `rsplit_once` lets
        // scope labels (e.g. a worktree root name) themselves contain
        // colons without breaking the parse.
        //
        // An empty scope (`/:<name>`) is the qualified form for a
        // global skill — see `SkillSource::scope_prefix`. The name
        // must be non-empty for the colon to be meaningful.
        if let Some((scope, prompt_name)) = command.rsplit_once(':')
            && !prompt_name.is_empty()
        {
            return Some(Self {
                prompt_name,
                arg_value,
                explicit_server_id: None,
                skill_scope: Some(scope),
            });
        }

        if let Some((server_id, prompt_name)) = command.split_once('.') {
            Some(Self {
                prompt_name,
                arg_value,
                explicit_server_id: Some(server_id),
                skill_scope: None,
            })
        } else {
            Some(Self {
                prompt_name: command,
                arg_value,
                explicit_server_id: None,
                skill_scope: None,
            })
        }
    }
}

/// Strip a leading `/cmd` slash command from the start of a text block,
/// returning whatever text comes after it. Mirrors the parsing in
/// [`Command::parse`]: leading whitespace is ignored when locating the `/`,
/// then everything up to (and including) the first whitespace inside the
/// stripped text is dropped. The remainder is preserved verbatim — including
/// any embedded newlines — because users may format their continuation
/// intentionally.
///
/// If the input doesn't begin with `/`, it is returned unchanged so callers
/// degrade gracefully rather than silently mangling unrelated text.
fn strip_slash_command_prefix(text: &str) -> String {
    let trimmed_start = text.trim_start();
    let Some(rest) = trimmed_start.strip_prefix('/') else {
        return text.to_string();
    };
    rest.split_once(char::is_whitespace)
        .map(|(_, after)| after.to_string())
        .unwrap_or_default()
}

struct NativeAgentModelSelector {
    session_id: acp_v2::SessionId,
    connection: NativeAgentConnection,
}

impl acp_thread::AgentModelSelector for NativeAgentModelSelector {
    fn list_models(&self, cx: &mut App) -> Task<Result<acp_thread::AgentModelList>> {
        log::debug!("NativeAgentConnection::list_models called");
        let list = self.connection.0.read(cx).models.model_list.clone();
        Task::ready(if list.is_empty() {
            Err(anyhow::anyhow!("No models available"))
        } else {
            Ok(list)
        })
    }

    fn select_model(&self, model_id: AgentModelId, cx: &mut App) -> Task<Result<()>> {
        log::debug!(
            "Setting model for session {}: {}",
            self.session_id,
            model_id
        );
        let Some(thread) = self
            .connection
            .0
            .read(cx)
            .sessions
            .get(&self.session_id)
            .map(|session| session.thread.clone())
        else {
            return Task::ready(Err(anyhow!("Session not found")));
        };

        let Some(model) = self.connection.0.read(cx).models.model_from_id(&model_id) else {
            return Task::ready(Err(anyhow!("Invalid model ID {}", model_id)));
        };

        let favorite = agent_settings::AgentSettings::get_global(cx)
            .favorite_models
            .iter()
            .find(|favorite| {
                favorite.provider.0 == model.provider_id().0.as_ref()
                    && favorite.model == model.id().0.as_ref()
            })
            .cloned();

        let LanguageModelSelection {
            enable_thinking,
            effort,
            speed,
            ..
        } = agent_settings::language_model_to_selection(&model, favorite.as_ref());

        thread.update(cx, |thread, cx| {
            thread.set_model(model, cx);
            thread.set_thinking_effort(effort, cx);
            thread.set_thinking_enabled(enable_thinking, cx);
            if let Some(speed) = speed {
                thread.set_speed(Some(speed), cx);
            }
            thread.save_default_model(cx);
        });

        Task::ready(Ok(()))
    }

    fn mark_thread_only(&self, cx: &mut App) {
        if let Some(thread) = self.connection.thread(&self.session_id, cx) {
            thread.update(cx, |thread, cx| thread.mark_thread_only(cx));
        }
    }

    fn selected_model(&self, cx: &mut App) -> Task<Result<acp_thread::AgentModelInfo>> {
        let Some(thread) = self
            .connection
            .0
            .read(cx)
            .sessions
            .get(&self.session_id)
            .map(|session| session.thread.clone())
        else {
            return Task::ready(Err(anyhow!("Session not found")));
        };
        let Some(model) = thread.read(cx).model() else {
            return Task::ready(Err(anyhow!("Model not found")));
        };
        let Some(provider) = LanguageModelRegistry::read_global(cx).provider(&model.provider_id())
        else {
            return Task::ready(Err(anyhow!("Provider not found")));
        };
        Task::ready(Ok(LanguageModels::map_language_model_to_info(
            model, &provider,
        )))
    }

    fn favorite_model_ids(&self, cx: &mut App) -> HashSet<AgentModelId> {
        agent_settings::AgentSettings::get_global(cx)
            .favorite_model_ids()
            .into_iter()
            .map(AgentModelId::from)
            .collect()
    }

    fn toggle_favorite_model(&self, model_id: AgentModelId, should_be_favorite: bool, cx: &App) {
        let selection = model_id_to_selection(&model_id, cx);
        let fs = self.connection.0.read(cx).fs.clone();
        update_settings_file(fs, cx, move |settings, _| {
            let agent = settings.agent.get_or_insert_default();
            if should_be_favorite {
                agent.add_favorite_model(selection.clone());
            } else {
                agent.remove_favorite_model(&selection);
            }
        });
    }

    fn watch(&self, cx: &mut App) -> Option<watch::Receiver<()>> {
        Some(self.connection.0.read(cx).models.watch())
    }

    fn should_render_footer(&self) -> bool {
        true
    }
}

fn subagent_model_id_to_selection(model_id: &AgentModelId, cx: &App) -> LanguageModelSelection {
    let settings = agent_settings::AgentSettings::get_global(cx);
    let Some((provider, model)) = model_id.as_ref().split_once('/') else {
        return model_id_to_selection(model_id, cx);
    };
    if let Some(selection) = settings.subagent_model.as_ref()
        && selection.provider.0 == provider
        && selection.model == model
    {
        return selection.clone();
    }
    model_id_to_selection(model_id, cx)
}

fn model_id_to_selection(model_id: &AgentModelId, cx: &App) -> LanguageModelSelection {
    let id = model_id.as_ref();
    let (provider, model) = id.split_once('/').unwrap_or(("", id));

    let provider_id = LanguageModelProviderId(provider.to_string().into());
    let model_id = LanguageModelId(model.to_string().into());
    let resolved = LanguageModelRegistry::global(cx)
        .read(cx)
        .provider(&provider_id)
        .and_then(|provider| {
            provider
                .provided_models(cx)
                .into_iter()
                .find(|model| model.id() == model_id)
        });

    let Some(resolved) = resolved else {
        return LanguageModelSelection {
            provider: provider.to_owned().into(),
            model: model.to_owned(),
            enable_thinking: false,
            effort: None,
            speed: None,
        };
    };

    let current_user_selection = agent_settings::AgentSettings::get_global(cx)
        .default_model
        .as_ref()
        .filter(|selection| {
            selection.provider.0 == resolved.provider_id().0.as_ref()
                && selection.model == resolved.id().0.as_ref()
        })
        .cloned();

    agent_settings::language_model_to_selection(&resolved, current_user_selection.as_ref())
}

pub static ZED_AGENT_ID: LazyLock<AgentId> = LazyLock::new(|| AgentId::new("Zed Agent"));

pub fn available_native_agent(cx: &App) -> AvailableAgent {
    let registry = LanguageModelRegistry::read_global(cx);
    let default = registry.default_model();
    let mut models = Vec::new();
    for provider in registry.providers() {
        if !provider.is_authenticated(cx) {
            continue;
        }
        let provider_id = provider.id();
        for model in provider.provided_models(cx) {
            let id = format!("{}/{}", provider_id.0, model.id().0);
            let is_default = default.as_ref().is_some_and(|default| {
                default.provider_id == provider_id && default.id == model.id
            });
            models.push(AvailableModel {
                id,
                name: model.name().0,
                is_default,
            });
        }
    }

    AvailableAgent {
        id: ZED_AGENT_ID.to_string(),
        name: ZED_AGENT_ID.0.clone(),
        is_native: true,
        models,
    }
}

struct NativeSessionSubmissions {
    connection: NativeAgentConnection,
    session_id: acp_v2::SessionId,
}

impl acp_thread::ReceiptSessionSubmissions for NativeSessionSubmissions {
    fn submit(
        &self,
        content: Vec<acp_v2::ContentBlock>,
        cx: &mut Context<acp_thread::AcpThread>,
    ) -> acp_thread::ReceiptSubmission {
        self.connection
            .submit_native(self.session_id.clone(), Some(content), cx)
            .0
            .into()
    }

    fn supports_retry(&self) -> bool {
        true
    }

    fn retry(&self, cx: &mut Context<acp_thread::AcpThread>) -> acp_thread::ReceiptSubmission {
        self.connection
            .submit_native(self.session_id.clone(), None, cx)
            .0
            .into()
    }
}

impl acp_thread::AgentConnection for NativeAgentConnection {
    fn agent_id(&self) -> AgentId {
        ZED_AGENT_ID.clone()
    }

    fn telemetry_id(&self) -> SharedString {
        "zed".into()
    }

    fn new_session(
        self: Rc<Self>,
        project: Entity<Project>,
        work_dirs: PathList,
        cx: &mut App,
    ) -> Task<Result<Entity<acp_thread::AcpThread>>> {
        log::debug!("Creating new thread for project at: {work_dirs:?}");
        Task::ready(Ok(self
            .0
            .update(cx, |agent, cx| agent.new_session(project, cx))))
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
    ) -> Task<Result<Entity<acp_thread::AcpThread>>> {
        let load = self
            .0
            .update(cx, |agent, cx| agent.open_thread(session_id, project, cx));
        cx.spawn(async move |cx| {
            let thread = load.await?;
            if let Some(title) = title {
                thread.update(cx, |thread, cx| {
                    if thread.title().is_none() {
                        thread.set_provisional_title(title, cx);
                    }
                });
            }
            Ok(thread)
        })
    }

    fn auth_methods(&self) -> &[acp_v2::AuthMethod] {
        &[] // No auth for in-process
    }

    fn authenticate(&self, _method: acp_v2::AuthMethodId, _cx: &mut App) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn model_selector(&self, session_id: &acp_v2::SessionId) -> Option<Rc<dyn AgentModelSelector>> {
        Some(Rc::new(NativeAgentModelSelector {
            session_id: session_id.clone(),
            connection: self.clone(),
        }) as Rc<dyn AgentModelSelector>)
    }

    fn receipt_submissions(
        &self,
        session_id: &acp_v2::SessionId,
        _cx: &App,
    ) -> Option<Rc<dyn acp_thread::ReceiptSessionSubmissions>> {
        Some(Rc::new(NativeSessionSubmissions {
            connection: self.clone(),
            session_id: session_id.clone(),
        }))
    }

    fn validate_prompt_content(&self, content: &[acp_v2::ContentBlock]) -> Result<()> {
        content
            .iter()
            .try_for_each(UserMessageContent::validate_content_block)
    }

    fn cancel(&self, session_id: &acp_v2::SessionId, cx: &mut App) -> Result<()> {
        log::info!("Cancelling on session: {}", session_id);
        self.0.update(cx, |agent, _cx| {
            agent.cancel_session(session_id);
        });
        Ok(())
    }

    fn truncate(
        &self,
        session_id: &acp_v2::SessionId,
        cx: &App,
    ) -> Option<Rc<dyn acp_thread::AgentSessionTruncate>> {
        self.0.read_with(cx, |agent, _cx| {
            agent.sessions.get(session_id).map(|session| {
                Rc::new(NativeAgentSessionTruncate {
                    thread: session.thread.clone(),
                    acp_thread: session.acp_thread.clone(),
                }) as _
            })
        })
    }

    fn set_title(
        &self,
        session_id: &acp_v2::SessionId,
        title: SharedString,
        cx: &mut App,
    ) -> Option<Task<Result<SharedString>>> {
        let thread = self.0.read(cx).sessions.get(session_id)?.thread.clone();
        if thread.read(cx).is_subagent() {
            return None;
        }
        thread.update(cx, |thread, cx| thread.set_title(title.clone(), cx));
        Some(Task::ready(Ok(title)))
    }

    fn session_list(&self, cx: &mut App) -> Option<Rc<dyn AgentSessionList>> {
        let thread_store = self.0.read(cx).thread_store.clone();
        Some(Rc::new(NativeAgentSessionList::new(thread_store, cx)) as _)
    }

    fn telemetry(&self) -> Option<Rc<dyn acp_thread::AgentTelemetry>> {
        Some(Rc::new(self.clone()) as Rc<dyn acp_thread::AgentTelemetry>)
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }
}

impl NativeAgentConnection {
    fn execute_retry_action(
        &self,
        session_id: acp_v2::SessionId,
        message_id: ClientUserMessageId,
        retry_action: Option<NativeRetryAction>,
        cx: &mut App,
    ) -> Task<Result<acp_v2::StopReason>> {
        match retry_action {
            Some(NativeRetryAction::Prompt(content)) => self.execute_prompt(
                message_id,
                acp_v2::PromptRequest::new(session_id, content),
                cx,
            ),
            Some(NativeRetryAction::Mcp {
                prompt_name,
                server_id,
                arguments,
                content,
            }) => self.0.update(cx, |agent, cx| {
                agent.send_mcp_prompt(
                    message_id,
                    session_id,
                    prompt_name,
                    server_id,
                    arguments,
                    content,
                    cx,
                )
            }),
            Some(NativeRetryAction::Skill { skill, content }) => self.0.update(cx, |agent, cx| {
                agent.send_skill_invocation(message_id, session_id, skill, content, cx)
            }),
            Some(NativeRetryAction::Compact) => self.0.update(cx, |agent, cx| {
                agent.send_compact_command(message_id, session_id, cx)
            }),
            None => self.run_turn(session_id, cx, |thread, cx| {
                thread.update(cx, |thread, cx| thread.resume(cx))
            }),
        }
    }

    fn execute_prompt(
        &self,
        client_user_message_id: acp_thread::ClientUserMessageId,
        params: acp_v2::PromptRequest,
        cx: &mut App,
    ) -> Task<Result<acp_v2::StopReason>> {
        let session_id = params.session_id.clone();
        log::info!("Received prompt request for session: {}", session_id);
        log::debug!("Prompt blocks count: {}", params.prompt.len());

        let Some(project_state) = self.0.read(cx).session_project_state(&session_id) else {
            log::error!("Session not found in prompt: {}", session_id);
            if self.0.read(cx).sessions.contains_key(&session_id) {
                log::error!(
                    "Session found in sessions map, but not in project state: {}",
                    session_id
                );
            }
            return Task::ready(Err(anyhow::anyhow!("Session not found")));
        };

        if let Err(error) =
            acp_thread::AgentConnection::validate_prompt_content(self, &params.prompt)
        {
            return Task::ready(Err(error));
        }

        let path_style = project_state.project.read(cx).path_style(cx);
        let agent = self.0.downgrade();
        let prepared_session_id = session_id.clone();
        self.run_turn(session_id, cx, move |thread, cx| {
            let content = params
                .prompt
                .into_iter()
                .map(|block| UserMessageContent::from_content_block(block, path_style))
                .collect::<Result<Vec<_>>>()?;
            log::debug!("Converted prompt to message: {} chars", content.len());
            log::debug!("Client user message id: {:?}", client_user_message_id);
            log::debug!("Message content: {:?}", content);

            thread.update(cx, |thread, cx| {
                thread.upsert_user_message(client_user_message_id, content.into(), cx)
            });
            agent.update(cx, |agent, _cx| {
                agent.mark_execution_history_prepared(&prepared_session_id)
            })??;
            thread.update(cx, |thread, cx| thread.send_existing(cx))
        })
    }
}

impl acp_thread::AgentTelemetry for NativeAgentConnection {
    fn thread_data(
        &self,
        session_id: &acp_v2::SessionId,
        cx: &mut App,
    ) -> Task<Result<serde_json::Value>> {
        let Some(session) = self.0.read(cx).sessions.get(session_id) else {
            return Task::ready(Err(anyhow!("Session not found")));
        };

        let task = session.thread.read(cx).to_db(cx);
        cx.background_spawn(async move {
            serde_json::to_value(task.await).context("Failed to serialize thread")
        })
    }
}

pub struct NativeAgentSessionList {
    thread_store: Entity<ThreadStore>,
    updates_tx: async_channel::Sender<acp_thread::SessionListUpdate>,
    updates_rx: async_channel::Receiver<acp_thread::SessionListUpdate>,
    _subscription: Subscription,
}

impl NativeAgentSessionList {
    fn new(thread_store: Entity<ThreadStore>, cx: &mut App) -> Self {
        let (tx, rx) = async_channel::unbounded();
        let this_tx = tx.clone();
        let subscription = cx.observe(&thread_store, move |_, _| {
            this_tx
                .try_send(acp_thread::SessionListUpdate::Refresh)
                .ok();
        });
        Self {
            thread_store,
            updates_tx: tx,
            updates_rx: rx,
            _subscription: subscription,
        }
    }

    pub fn thread_store(&self) -> &Entity<ThreadStore> {
        &self.thread_store
    }
}

impl AgentSessionList for NativeAgentSessionList {
    fn list_sessions(
        &self,
        _request: AgentSessionListRequest,
        cx: &mut App,
    ) -> Task<Result<AgentSessionListResponse>> {
        let sessions = self
            .thread_store
            .read(cx)
            .entries()
            .map(|entry| AgentSessionInfo::from(&entry))
            .collect();
        Task::ready(Ok(AgentSessionListResponse::new(sessions)))
    }

    fn supports_delete(&self) -> bool {
        true
    }

    fn delete_session(&self, session_id: &acp_v2::SessionId, cx: &mut App) -> Task<Result<()>> {
        self.thread_store
            .update(cx, |store, cx| store.delete_thread(session_id.clone(), cx))
    }

    fn delete_sessions(&self, cx: &mut App) -> Task<Result<()>> {
        self.thread_store
            .update(cx, |store, cx| store.delete_threads(cx))
    }

    fn watch(
        &self,
        _cx: &mut App,
    ) -> Option<async_channel::Receiver<acp_thread::SessionListUpdate>> {
        Some(self.updates_rx.clone())
    }

    fn notify_refresh(&self) {
        self.updates_tx
            .try_send(acp_thread::SessionListUpdate::Refresh)
            .ok();
    }

    fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
        self
    }
}

struct NativeAgentSessionTruncate {
    thread: Entity<Thread>,
    acp_thread: WeakEntity<AcpThread>,
}

impl acp_thread::AgentSessionTruncate for NativeAgentSessionTruncate {
    fn run(
        &self,
        client_user_message_id: acp_thread::ClientUserMessageId,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let cancellation = match self.acp_thread.update(cx, |thread, cx| thread.cancel(cx)) {
            Ok(cancellation) => cancellation,
            Err(error) => return Task::ready(Err(error)),
        };
        let thread = self.thread.clone();
        let acp_thread = self.acp_thread.clone();
        cx.spawn(async move |cx| {
            // An MCP prompt, skill, or compaction may still be preparing before
            // the model turn starts, so cancel it before truncating.
            cancellation.await?;
            let usage = thread.update(cx, |thread, cx| {
                thread.truncate(client_user_message_id, cx)?;
                anyhow::Ok(thread.latest_token_usage())
            })?;
            acp_thread
                .update(cx, |thread, cx| thread.update_token_usage(usage, cx))
                .log_err();
            Ok(())
        })
    }
}

pub struct NativeThreadEnvironment {
    agent: WeakEntity<NativeAgent>,
    thread: WeakEntity<Thread>,
    acp_thread: WeakEntity<AcpThread>,
}

impl NativeThreadEnvironment {
    pub(crate) fn create_subagent_thread(
        &self,
        label: String,
        model: Option<AgentModelId>,
        cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>> {
        let model = if let Some(model_id) = model {
            let available = self.agent.read_with(cx, |agent, _| {
                agent.models.model_from_id(&model_id).is_some()
            })?;
            if !available {
                anyhow::bail!(
                    "Model {model_id} is unavailable. Call list_agents_and_models to inspect available models."
                );
            }
            Some(subagent_model_id_to_selection(&model_id, cx))
        } else {
            None
        };
        let Some(parent_thread_entity) = self.thread.upgrade() else {
            anyhow::bail!("Parent thread no longer exists".to_string());
        };
        let parent_thread = parent_thread_entity.read(cx);
        let current_depth = parent_thread.depth();
        let parent_session_id = parent_thread.id().clone();

        if current_depth >= MAX_SUBAGENT_DEPTH {
            return Err(anyhow!(
                "Maximum subagent depth ({}) reached",
                MAX_SUBAGENT_DEPTH
            ));
        }

        let subagent_thread: Entity<Thread> = cx.new(|cx| {
            let mut thread = Thread::new_subagent(&parent_thread_entity, model.as_ref(), cx);
            thread.set_title(label.into(), cx);
            thread
        });

        let session_id = subagent_thread.read(cx).id().clone();

        let acp_thread = self
            .agent
            .update(cx, |agent, cx| -> Result<Entity<AcpThread>> {
                let project_id = agent
                    .sessions
                    .get(&parent_session_id)
                    .map(|s| s.project_id)
                    .context("parent session not found")?;
                Ok(agent.register_session(subagent_thread.clone(), project_id, cx))
            })??;
        self.acp_thread
            .update(cx, |parent, cx| {
                parent.register_subagent(acp_thread.clone(), cx)
            })
            .context("Parent thread no longer exists")?;

        let depth = current_depth + 1;

        telemetry::event!(
            "Subagent Started",
            session = parent_thread_entity.read(cx).id().to_string(),
            subagent_session = session_id.to_string(),
            depth,
            is_resumed = false,
        );

        self.prompt_subagent(session_id, subagent_thread, acp_thread)
    }

    pub(crate) fn resume_subagent_thread(
        &self,
        session_id: acp_v2::SessionId,
        cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>> {
        let (subagent_thread, acp_thread) = self.agent.update(cx, |agent, _cx| {
            let session = agent
                .sessions
                .get(&session_id)
                .ok_or_else(|| anyhow!("No subagent session found with id {session_id}"))?;
            let acp_thread = session
                .acp_thread
                .upgrade()
                .ok_or_else(|| anyhow!("Subagent session {session_id} was released"))?;
            anyhow::Ok((session.thread.clone(), acp_thread))
        })??;

        let depth = subagent_thread.read(cx).depth();

        if let Some(parent_thread_entity) = self.thread.upgrade() {
            telemetry::event!(
                "Subagent Started",
                session = parent_thread_entity.read(cx).id().to_string(),
                subagent_session = session_id.to_string(),
                depth,
                is_resumed = true,
            );
        }

        self.prompt_subagent(session_id, subagent_thread, acp_thread)
    }

    fn prompt_subagent(
        &self,
        session_id: acp_v2::SessionId,
        subagent_thread: Entity<Thread>,
        acp_thread: Entity<acp_thread::AcpThread>,
    ) -> Result<Rc<dyn SubagentHandle>> {
        let Some(parent_thread_entity) = self.thread.upgrade() else {
            anyhow::bail!("Parent thread no longer exists".to_string());
        };
        Ok(Rc::new(NativeSubagentHandle::new(
            session_id,
            subagent_thread,
            acp_thread,
            parent_thread_entity,
        )) as _)
    }
}

impl ThreadEnvironment for NativeThreadEnvironment {
    fn create_terminal(
        &self,
        command: String,
        extra_env: Vec<(String, String)>,
        cwd: Option<PathBuf>,
        output_byte_limit: Option<u64>,
        sandbox_wrap: Option<acp_thread::SandboxWrap>,
        cx: &mut AsyncApp,
    ) -> Task<Result<Rc<dyn TerminalHandle>>> {
        // On Seatbelt-style sandboxes (macOS) there's no tmpfs overlay, so to
        // give the command a writable temp area we point `$TMPDIR`/`$TMP`/
        // `$TEMP` at a per-thread directory inside the sandbox's writable
        // scope. Doing this even when sandboxing is disabled keeps `$TMPDIR`
        // stable so the model can't infer sandbox state from it.
        //
        // Only do this for local projects. For remote projects the temp
        // directory would be created on the client, but the terminal runs on
        // the remote host, so pointing `$TMPDIR` (and the sandbox writable
        // scope) at a client-side path would leak client environment into the
        // remote terminal and reference a directory that doesn't exist there.
        //
        // Linux and Windows are excluded: the bwrap sandbox on Linux mounts a
        // fresh, writable `tmpfs` over `/tmp`, and the Windows sandbox gives
        // each command its own writable `%TEMP%`, so the environment looks like
        // a normal filesystem with no special `$TMPDIR` (which would only make
        // the sandbox more obviously Zed-specific).
        #[cfg_attr(any(target_os = "linux", target_os = "windows"), allow(unused_mut))]
        let mut extra_env = extra_env;
        #[cfg_attr(any(target_os = "linux", target_os = "windows"), allow(unused_mut))]
        let mut sandbox_wrap = sandbox_wrap;
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            let temp_dir = self.thread.update(cx, |thread, cx| {
                thread
                    .project()
                    .read(cx)
                    .is_local()
                    .then(|| thread.sandboxed_terminal_temp_dir(cx))
            });
            match temp_dir {
                Ok(Some(Ok(temp_dir))) => {
                    // Canonicalize so the path matches what the sandbox
                    // resolves symlinks to (e.g. `/var` -> `/private/var` on
                    // macOS). `$TMPDIR` and the writable-scope entry below must
                    // agree, and they must agree with the path the kernel
                    // actually checks.
                    let temp_dir = temp_dir.canonicalize().unwrap_or(temp_dir);
                    let temp_dir_string = temp_dir.to_string_lossy().into_owned();
                    extra_env.extend([
                        ("TMPDIR".into(), temp_dir_string.clone()),
                        ("TMP".into(), temp_dir_string.clone()),
                        ("TEMP".into(), temp_dir_string),
                    ]);
                    // The command's `$TMPDIR` must live inside the sandbox's
                    // writable scope. The per-thread temp directory is owned
                    // here (not in the terminal tool that assembles the rest
                    // of the writable set), so add it whenever the command is
                    // sandboxed.
                    if let Some(sandbox_wrap) = &mut sandbox_wrap {
                        sandbox_wrap.writable_paths.push(temp_dir);
                    }
                }
                Ok(None) => {}
                Ok(Some(Err(error))) => return Task::ready(Err(error)),
                Err(error) => return Task::ready(Err(error)),
            };
        }
        let shell = match self.thread.read_with(cx, |thread, cx| {
            crate::sandboxing::terminal_shell(thread.project().read(cx), cx)
        }) {
            Ok(shell) => shell,
            Err(error) => return Task::ready(Err(error)),
        };
        let task = self.acp_thread.update(cx, |thread, cx| {
            thread.create_terminal(
                command,
                vec![],
                extra_env,
                cwd,
                output_byte_limit,
                sandbox_wrap,
                shell,
                cx,
            )
        });

        let acp_thread = self.acp_thread.clone();
        cx.spawn(async move |cx| {
            let terminal = task?.await?;

            let (drop_tx, drop_rx) = oneshot::channel();
            let terminal_id = terminal.read_with(cx, |terminal, _cx| terminal.id().clone());

            cx.spawn(async move |cx| {
                drop_rx.await.ok();
                acp_thread.update(cx, |thread, cx| thread.release_terminal(terminal_id, cx))
            })
            .detach();

            let handle = AcpTerminalHandle {
                terminal,
                _drop_tx: Some(drop_tx),
            };

            Ok(Rc::new(handle) as _)
        })
    }

    fn create_subagent(
        &self,
        label: String,
        model: Option<AgentModelId>,
        cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>> {
        self.create_subagent_thread(label, model, cx)
    }

    fn resume_subagent(
        &self,
        session_id: acp_v2::SessionId,
        cx: &mut App,
    ) -> Result<Rc<dyn SubagentHandle>> {
        self.resume_subagent_thread(session_id, cx)
    }

    fn create_sibling_thread(
        &self,
        request: SiblingThreadRequest,
        cx: &mut AsyncApp,
    ) -> Task<Result<SiblingThreadInfo>> {
        let host = match self
            .agent
            .read_with(cx, |agent, _| agent.sibling_thread_host())
        {
            Ok(Some(host)) => host,
            Ok(None) => {
                return Task::ready(Err(anyhow!(
                    "No sibling-thread host is registered. This usually means the \
                     agent panel hasn't been initialized in this workspace."
                )));
            }
            Err(err) => return Task::ready(Err(err)),
        };
        host.create_sibling_thread(request, cx)
    }

    fn run_subagent_in_background(
        &self,
        subagent: Rc<dyn SubagentHandle>,
        message: String,
        cx: &mut App,
    ) -> Result<()> {
        run_subagent_in_background_for(
            self.agent.clone(),
            subagent,
            message,
            self.thread.clone(),
            self.acp_thread.clone(),
            cx,
        );
        Ok(())
    }

    fn stop_background_subagent(
        &self,
        session_id: acp_v2::SessionId,
        immediately: bool,
        cx: &mut App,
    ) -> Task<Result<String>> {
        let subagent = match self
            .thread
            .read_with(cx, |thread, cx| thread.background_subagent(&session_id, cx))
        {
            Ok(Some(subagent)) => subagent,
            Ok(None) => {
                return Task::ready(Err(anyhow!(
                    "No agent with session_id {session_id} is running in the background. \
                     It may have finished already."
                )));
            }
            Err(error) => return Task::ready(Err(error)),
        };
        // A subagent waiting for work it left in the background is on no step, and
        // no run of it is under way to end and report.
        let waiting = !subagent.read(cx).has_subagent_run();
        if !immediately && !waiting {
            subagent.update(cx, |thread, _| thread.stop_at_next_boundary());
            return Task::ready(Ok(
                "The agent will stop once it finishes the step it is on. Its last message \
                 will be delivered to you as a new message, with status \"stopped\" unless \
                 the agent finishes its work first."
                    .to_string(),
            ));
        }
        let stopped = subagent.update(cx, |thread, cx| thread.stop_for_parent(cx));
        let parent = self.thread.clone();
        cx.spawn(async move |cx| {
            stopped.await;
            // A run under way stops working for this thread when it ends; a subagent
            // that was waiting has no run to do that.
            parent
                .update(cx, |parent, cx| {
                    parent.unregister_background_subagent(&session_id, cx)
                })
                .ok();
            let partial_output =
                subagent.read_with(cx, |thread, _| thread.subagent_partial_output());
            anyhow::Ok(if partial_output.is_empty() {
                "The agent was stopped before it produced any output.".to_string()
            } else {
                format!(
                    "The agent was stopped. What it had produced (last 3 messages, up to \
                     4096 characters each):\n\n{partial_output}"
                )
            })
        })
    }

    fn register_background_command(
        &self,
        id: acp_v2::TerminalId,
        command: String,
        terminal: Rc<dyn TerminalHandle>,
        cx: &mut App,
    ) {
        self.thread
            .update(cx, |thread, cx| {
                thread.register_background_command(id, command.into(), terminal, cx)
            })
            .log_err();
    }

    fn background_command_finished(&self, id: &acp_v2::TerminalId, cx: &mut App) -> bool {
        self.thread
            .update(cx, |thread, cx| thread.background_command_finished(id, cx))
            .unwrap_or(false)
    }

    fn background_command_terminal(
        &self,
        id: &acp_v2::TerminalId,
        cx: &mut App,
    ) -> Result<Rc<dyn TerminalHandle>> {
        self.thread
            .read_with(cx, |thread, _| thread.background_command_terminal(id))?
            .ok_or_else(|| {
                anyhow!(
                    "No command with terminal_id {} is running in the background. If it \
                     finished, its result is delivered to you as a message.",
                    id.0
                )
            })
    }

    fn stop_background_command(
        &self,
        id: acp_v2::TerminalId,
        cx: &mut App,
    ) -> Task<Result<String>> {
        let terminal = match self
            .thread
            .update(cx, |thread, _| thread.stop_background_command(&id))
        {
            Ok(Some(terminal)) => terminal,
            Ok(None) => {
                return Task::ready(Err(anyhow!(
                    "No command with terminal_id {} is running in the background. \
                     It may have finished already.",
                    id.0
                )));
            }
            Err(error) => return Task::ready(Err(error)),
        };
        cx.spawn(async move |cx| {
            terminal.kill(cx)?;
            terminal.wait_for_exit(cx)?.await;
            let output = terminal.current_output(cx)?;
            anyhow::Ok(if output.output.trim().is_empty() {
                "The command was stopped. It had not printed anything.".to_string()
            } else {
                format!(
                    "The command was stopped. Its output:\n\n```\n{}\n```",
                    output.output.trim()
                )
            })
        })
    }

    fn deliver_background_message(&self, message: String, cx: &mut App) -> Result<()> {
        let agent = self.agent.clone();
        let thread = self.thread.clone();
        let acp_thread = self.acp_thread.clone();
        // Counted right away: the work this result comes from no longer counts as
        // running, and a subagent run ending in between must still wait for it.
        thread.update(cx, |thread, _| begin_delivery(thread))?;
        cx.spawn(async move |cx| {
            deliver_counted_message_when_idle(agent, thread, acp_thread, message, cx)
                .await
                .log_err();
        })
        .detach();
        Ok(())
    }

    fn list_available_agents(&self, cx: &mut App) -> Result<AvailableAgents> {
        let host = self
            .agent
            .read_with(cx, |agent, _| agent.sibling_thread_host())?;
        if let Some(host) = host {
            host.list_available_agents(cx)
        } else {
            Ok(AvailableAgents {
                agents: vec![available_native_agent(cx)],
            })
        }
    }
}

/// The error a background subagent's run ends with when the agent that started
/// it stopped it.
#[derive(Debug)]
struct StoppedByParent;

impl std::fmt::Display for StoppedByParent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Stopped by the agent that started it")
    }
}

impl std::error::Error for StoppedByParent {}

/// The error a subagent's run ends with when the agent that started it sent a
/// newer message while it was still working. The run of the newer message
/// reports for both.
#[derive(Debug)]
struct SupersededByNewerMessage;

impl std::fmt::Display for SupersededByNewerMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "The agent received a newer message from you before it finished. Its result \
             will come with the result of that message.",
        )
    }
}

impl std::error::Error for SupersededByNewerMessage {}

/// Starts `message` on `subagent` without waiting for it. Its final message is
/// delivered to `parent_thread` as a new message once it finishes.
fn run_subagent_in_background_for(
    agent: WeakEntity<NativeAgent>,
    subagent: Rc<dyn SubagentHandle>,
    message: String,
    parent_thread: WeakEntity<Thread>,
    parent_acp_thread: WeakEntity<AcpThread>,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        let subagent_session_id = subagent.id();
        let result = subagent.send_in_background(message, cx).await;
        // The call that stopped the agent already returned its outcome, and the
        // run of a newer message reports for the run it superseded.
        if result.as_ref().is_err_and(|error| {
            error.is::<StoppedByParent>() || error.is::<SupersededByNewerMessage>()
        }) {
            return;
        }
        let (stopped, still_working) = cx.update(|cx| {
            (
                subagent.stopped_after_current_step(cx),
                subagent.left_background_work(cx),
            )
        });
        let message =
            background_agent_result_message(&subagent_session_id, result, stopped, still_working);
        deliver_message_when_idle(agent, parent_thread, parent_acp_thread, message, cx)
            .await
            .log_err();
    })
    .detach();
}

const BACKGROUND_AGENT_RESULT_PREFIX: &str = "<background_agent_result session_id=\"";

const BACKGROUND_COMMAND_RESULT_PREFIX: &str = "<background_command_result";

/// What finished in the background and reported back to a thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackgroundResultSource {
    /// A subagent started with `spawn_agent`, by session id.
    Agent(acp_v2::SessionId),
    /// A command started with the terminal tool, by terminal id. Results
    /// delivered before they carried the id have none.
    Command(Option<acp_v2::TerminalId>),
}

/// What `text` reports, when `text` is one of the messages that deliver the
/// result of background work to a thread.
pub fn background_result_source(text: &str) -> Option<BackgroundResultSource> {
    if let Some(rest) = text.strip_prefix(BACKGROUND_AGENT_RESULT_PREFIX) {
        let (session_id, _) = rest.split_once('"')?;
        Some(BackgroundResultSource::Agent(acp_v2::SessionId::new(
            session_id,
        )))
    } else if let Some(rest) = text.strip_prefix(BACKGROUND_COMMAND_RESULT_PREFIX) {
        let terminal_id = rest
            .strip_prefix(" terminal_id=\"")
            .and_then(|rest| rest.split_once('"'))
            .map(|(terminal_id, _)| acp_v2::TerminalId::new(terminal_id));
        Some(BackgroundResultSource::Command(terminal_id))
    } else {
        None
    }
}

/// The `status` that `text` reports, when `text` is one of the messages that
/// deliver the result of background work and its opening tag has one.
pub fn background_result_status(text: &str) -> Option<&str> {
    background_result_source(text)?;
    let (opening_tag, _) = text.split_once('>')?;
    let (_, rest) = opening_tag.split_once(" status=\"")?;
    let (status, _) = rest.split_once('"')?;
    Some(status)
}

// These results reach the model as a user message, the only role a new turn
// can start from, so they have to say that the user didn't write them.

fn background_agent_result_message(
    subagent_session_id: &acp_v2::SessionId,
    result: Result<String>,
    stopped_after_current_step: bool,
    still_working: bool,
) -> String {
    // A run that was asked to stop can end on a step that has no text, which
    // reads as an error but is the outcome that was asked for.
    let (status, body) = match result {
        Ok(output) if stopped_after_current_step => ("stopped", output),
        Ok(output) if still_working => ("working", output),
        Ok(output) => ("completed", output),
        Err(error) if stopped_after_current_step => ("stopped", format!("{error:#}")),
        Err(error) => ("error", format!("{error:#}")),
    };
    let note = if status == "working" {
        format!(
            "This message was generated automatically when a background agent you started \
             with `spawn_agent` ended a turn. {SUBAGENT_STILL_WORKING_NOTE} It was not \
             written by the user."
        )
    } else {
        "This message was generated automatically when a background agent you started \
         with `spawn_agent` stopped. It was not written by the user."
            .to_string()
    };
    format!(
        "{BACKGROUND_AGENT_RESULT_PREFIX}{subagent_session_id}\" status=\"{status}\">\n\
         {body}\n\
         </background_agent_result>\n\n\
         {note}"
    )
}

/// Tells the agent that started a subagent that the subagent's message is a
/// progress update: it left work running in the background and carries on
/// once that work reports back.
const SUBAGENT_STILL_WORKING_NOTE: &str = "The agent is not done: commands or agents it \
    started in the background are still running. When they finish, it carries on, and \
    its next message reaches you the same way. This is a progress update, not its final \
    result.";

pub(crate) fn background_command_result_message(
    terminal_id: &acp_v2::TerminalId,
    command: &str,
    outcome: &str,
) -> String {
    format!(
        "{BACKGROUND_COMMAND_RESULT_PREFIX} terminal_id=\"{}\">\n\
         Command: {command}\n\n\
         {outcome}\n\
         </background_command_result>\n\n\
         This message was generated automatically when a command you started in the \
         background finished. It was not written by the user.",
        terminal_id.0
    )
}

// Background work doesn't survive Zed quitting. When a thread that had some
// running is reopened, these messages say what will never report back.

pub(crate) fn interrupted_background_agent_message(
    subagent_session_id: &acp_v2::SessionId,
    title: &str,
) -> String {
    format!(
        "{BACKGROUND_AGENT_RESULT_PREFIX}{subagent_session_id}\" status=\"interrupted\">\n\
         Zed was closed while the agent \"{title}\" was working, so its run ended without \
         reporting back. What it did until then is kept in its own thread. Check its \
         effects before relying on them.\n\
         </background_agent_result>\n\n\
         This message was generated automatically when Zed reopened this thread. It was \
         not written by the user."
    )
}

pub(crate) fn interrupted_background_command_message(
    terminal_id: &acp_v2::TerminalId,
    command: &str,
) -> String {
    format!(
        "{BACKGROUND_COMMAND_RESULT_PREFIX} terminal_id=\"{}\" status=\"interrupted\">\n\
         Command: {command}\n\n\
         Zed was closed while this command was running, so it never reported back and \
         its output was not kept. Check its effects before relying on them.\n\
         </background_command_result>\n\n\
         This message was generated automatically when Zed reopened this thread. It was \
         not written by the user.",
        terminal_id.0
    )
}

// Stopping a thread from the sidebar also stops the work it started in the
// background. These messages say what will never report back.

pub(crate) fn stopped_background_agent_message(
    subagent_session_id: &acp_v2::SessionId,
    title: &str,
) -> String {
    format!(
        "{BACKGROUND_AGENT_RESULT_PREFIX}{subagent_session_id}\" status=\"stopped\">\n\
         The user stopped this thread, which also stopped the agent \"{title}\" before it \
         reported back. What it did until then is kept in its own thread. Check its \
         effects before relying on them.\n\
         </background_agent_result>\n\n\
         This message was generated automatically when the user stopped this thread. It \
         was not written by the user."
    )
}

pub(crate) fn user_stopped_waiting_background_agent_message(
    subagent_session_id: &acp_v2::SessionId,
    title: &str,
) -> String {
    format!(
        "{BACKGROUND_AGENT_RESULT_PREFIX}{subagent_session_id}\" status=\"stopped\">\n\
         The user stopped the agent \"{title}\" while it waited for work it had started \
         in the background, which was stopped too. What it did until then is kept in its \
         own thread. Check its effects before relying on them.\n\
         </background_agent_result>\n\n\
         This message was generated automatically when the user stopped that agent. It \
         was not written by the user."
    )
}

pub(crate) fn stopped_background_command_message(
    terminal_id: &acp_v2::TerminalId,
    command: &str,
) -> String {
    format!(
        "{BACKGROUND_COMMAND_RESULT_PREFIX} terminal_id=\"{}\" status=\"stopped\">\n\
         Command: {command}\n\n\
         The user stopped this thread, which also killed this command before it finished. \
         Its output was not kept. Check its effects before relying on them.\n\
         </background_command_result>\n\n\
         This message was generated automatically when the user stopped this thread. It \
         was not written by the user.",
        terminal_id.0
    )
}

/// Delivers `message`, the result of background work, to a thread as a new
/// message. A thread that is mid-turn is steered: its turn ends at the next
/// message boundary and the message follows, the way a steering message from
/// the user does. An idle thread starts a new turn right away.
///
/// A subagent's run waits for the turns these messages start, so that it
/// reports what the subagent did with them. A subagent that no run is under way
/// for gets a run of its own, which reports to the agent that started it.
async fn deliver_message_when_idle(
    agent: WeakEntity<NativeAgent>,
    thread: WeakEntity<Thread>,
    acp_thread: WeakEntity<AcpThread>,
    message: String,
    cx: &mut AsyncApp,
) -> Result<()> {
    thread.update(cx, |thread, _| begin_delivery(thread))?;
    deliver_counted_message_when_idle(agent, thread, acp_thread, message, cx).await
}

/// Counts a message that `deliver_counted_message_when_idle` will deliver.
fn begin_delivery(thread: &mut Thread) {
    thread.begin_waiting_for_idle();
    thread.begin_background_delivery();
}

/// `deliver_message_when_idle` for a message `begin_delivery` already counted.
async fn deliver_counted_message_when_idle(
    agent: WeakEntity<NativeAgent>,
    thread: WeakEntity<Thread>,
    acp_thread: WeakEntity<AcpThread>,
    message: String,
    cx: &mut AsyncApp,
) -> Result<()> {
    let idle = wait_until_not_generating(&acp_thread, cx).await;
    thread.update(cx, |thread, _| thread.finish_waiting_for_idle())?;
    let submitted = idle.and_then(|()| {
        cx.update(|cx| submit_background_message(&agent, &thread, &acp_thread, message, cx))
    });
    let completion = match submitted {
        Ok(Some(completion)) => completion,
        Ok(None) => {
            thread.update(cx, |thread, cx| thread.finish_background_delivery(None, cx))?;
            return Ok(());
        }
        Err(error) => {
            thread
                .update(cx, |thread, cx| thread.finish_background_delivery(None, cx))
                .ok();
            return Err(error);
        }
    };
    let outcome = completion.await;
    thread.update(cx, |thread, cx| {
        thread.finish_background_delivery(Some(outcome), cx)
    })?;
    Ok(())
}

/// Starts the turn of a background result on an idle thread and returns how
/// it ends, or `None` when the result went to a run of the subagent instead.
fn submit_background_message(
    agent: &WeakEntity<NativeAgent>,
    thread: &WeakEntity<Thread>,
    acp_thread: &WeakEntity<AcpThread>,
    message: String,
    cx: &mut App,
) -> Result<Option<Task<Result<acp_v2::StopReason>>>> {
    let thread = thread.upgrade().context("Thread no longer exists")?;
    let acp_thread = acp_thread.upgrade().context("Thread no longer exists")?;
    if let Some((subagent, parent_thread, parent_acp_thread)) =
        subagent_without_run(agent, &thread, &acp_thread, cx)
    {
        run_subagent_in_background_for(
            agent.clone(),
            subagent,
            message,
            parent_thread,
            parent_acp_thread,
            cx,
        );
        return Ok(None);
    }
    let connection = acp_thread
        .read(cx)
        .connection()
        .clone()
        .into_any()
        .downcast::<NativeAgentConnection>()
        .map_err(|_| anyhow!("Thread connection is not native"))?;
    Ok(Some(connection.send_and_wait_for_completion(
        acp_thread,
        vec![message.into()],
        cx,
    )))
}

/// When `thread` is a subagent that no run is under way for, a handle to start
/// one, with the threads of the agent that started it.
fn subagent_without_run(
    agent: &WeakEntity<NativeAgent>,
    thread: &Entity<Thread>,
    acp_thread: &Entity<AcpThread>,
    cx: &App,
) -> Option<(
    Rc<dyn SubagentHandle>,
    WeakEntity<Thread>,
    WeakEntity<AcpThread>,
)> {
    let subagent = thread.read(cx);
    if subagent.has_subagent_run() {
        return None;
    }
    let parent_session_id = subagent.parent_thread_id()?;
    let session_id = subagent.id().clone();
    let agent = agent.upgrade()?;
    let parent = agent.read(cx).sessions.get(&parent_session_id)?;
    let parent_thread = parent.thread.clone();
    let parent_acp_thread = parent.acp_thread.clone();
    let handle = NativeSubagentHandle::new(
        session_id,
        thread.clone(),
        acp_thread.clone(),
        parent_thread.clone(),
    );
    Some((
        Rc::new(handle) as Rc<dyn SubagentHandle>,
        parent_thread.downgrade(),
        parent_acp_thread,
    ))
}

/// Waits until no background result is on its way to `thread`, including the
/// turns those results start.
async fn wait_for_background_deliveries(thread: &Entity<Thread>, cx: &mut AsyncApp) {
    let (changed_tx, mut changed_rx) = mpsc::unbounded();
    let _subscription = cx.update(|cx| {
        cx.observe(thread, move |_, _| {
            changed_tx.unbounded_send(()).ok();
        })
    });
    while thread.read_with(cx, |thread, _| thread.has_background_deliveries()) {
        if changed_rx.next().await.is_none() {
            return;
        }
    }
}

async fn wait_until_not_generating(
    thread: &WeakEntity<AcpThread>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let (changed_tx, mut changed_rx) = mpsc::unbounded();
    let _subscription = cx.update(|cx| {
        let thread = thread.upgrade().context("Parent thread no longer exists")?;
        anyhow::Ok(
            cx.subscribe(&thread, move |_, _: &acp_thread::AcpThreadEvent, _| {
                changed_tx.unbounded_send(()).ok();
            }),
        )
    })?;
    loop {
        let generating = thread.read_with(cx, |thread, _| {
            thread.status() == acp_thread::ThreadStatus::Generating
        })?;
        if !generating {
            return Ok(());
        }
        changed_rx
            .next()
            .await
            .context("Parent thread no longer exists")?;
    }
}

pub struct NativeSubagentHandle {
    session_id: acp_v2::SessionId,
    parent_thread: WeakEntity<Thread>,
    subagent_thread: Entity<Thread>,
    acp_thread: Entity<acp_thread::AcpThread>,
}

impl NativeSubagentHandle {
    fn new(
        session_id: acp_v2::SessionId,
        subagent_thread: Entity<Thread>,
        acp_thread: Entity<acp_thread::AcpThread>,
        parent_thread_entity: Entity<Thread>,
    ) -> Self {
        NativeSubagentHandle {
            session_id,
            subagent_thread,
            parent_thread: parent_thread_entity.downgrade(),
            acp_thread,
        }
    }
}

impl SubagentHandle for NativeSubagentHandle {
    fn id(&self) -> acp_v2::SessionId {
        self.session_id.clone()
    }

    fn num_entries(&self, cx: &App) -> usize {
        self.acp_thread.read(cx).entries().len()
    }

    fn send(&self, message: String, cx: &AsyncApp) -> Task<Result<String>> {
        self.run(message, false, cx)
    }

    fn send_in_background(&self, message: String, cx: &AsyncApp) -> Task<Result<String>> {
        self.run(message, true, cx)
    }

    fn stopped_after_current_step(&self, cx: &App) -> bool {
        self.subagent_thread.read(cx).was_stopped_at_boundary()
    }

    fn left_background_work(&self, cx: &App) -> bool {
        self.subagent_thread.read(cx).run_left_background_work()
    }
}

impl NativeSubagentHandle {
    fn run(&self, message: String, in_background: bool, cx: &AsyncApp) -> Task<Result<String>> {
        let thread = self.subagent_thread.clone();
        let acp_thread = self.acp_thread.clone();
        let subagent_session_id = self.session_id.clone();
        let parent_thread = self.parent_thread.clone();

        cx.spawn(async move |cx| {
            let run = cx.update(|cx| {
                let generating =
                    acp_thread.read(cx).status() == acp_thread::ThreadStatus::Generating;
                parent_thread
                    .update(cx, |parent_thread, cx| {
                        if in_background {
                            parent_thread.register_background_subagent(thread.downgrade(), cx)
                        } else {
                            parent_thread.register_running_subagent(thread.downgrade())
                        }
                    })
                    .ok();
                thread.update(cx, |thread, _| {
                    thread.clear_stop_request();
                    thread.set_run_left_background_work(false);
                    thread.begin_subagent_run(generating)
                })
            });

            // A message sent while the agent works steers it instead of interrupting
            // it: the turn under way ends at its next message boundary, and this
            // message starts the next one.
            thread.update(cx, |thread, _| thread.begin_waiting_for_idle());
            let idle = wait_until_not_generating(&acp_thread.downgrade(), cx).await;
            thread.update(cx, |thread, _| thread.finish_waiting_for_idle());

            let (task, token_limit_rx, _subscription) = cx.update(|cx| {
                let ratio_before_prompt = thread
                    .read(cx)
                    .latest_token_usage()
                    .map_or(TokenUsageRatio::Normal, |usage| usage.ratio());
                let (token_limit_tx, token_limit_rx) = oneshot::channel();
                let mut token_limit_tx = Some(token_limit_tx);
                let subscription = cx.subscribe(
                    &thread,
                    move |thread, event: &TokenUsageUpdated, cx| {
                        if !thread.read(cx).auto_compaction_enabled(cx)
                            && event.0.as_ref().is_some_and(|usage| usage.ratio() > ratio_before_prompt)
                            && let Some(sender) = token_limit_tx.take()
                        {
                            sender.send(()).ok();
                        }
                    },
                );
                // Stopped while its message waited for the step under way: the
                // message is not sent.
                let task = if run.was_stopped_by_parent() {
                    Task::ready(Ok(acp_v2::StopReason::Cancelled))
                } else {
                    match idle.and_then(|()| {
                        acp_thread.read(cx).connection().clone().into_any()
                            .downcast::<NativeAgentConnection>()
                            .map_err(|_| anyhow!("Subagent connection is not native"))
                    }) {
                        Ok(connection) => connection.send_and_wait_for_completion(
                            acp_thread.clone(), vec![message.into()], cx,
                        ),
                        Err(error) => Task::ready(Err(error)),
                    }
                };
                (task, token_limit_rx, subscription)
            });

            let mut task = task.fuse();
            let response = futures::select_biased! {
                response = task => response,
                _ = token_limit_rx.fuse() => {
                    if thread.read_with(cx, |thread, _| thread.is_turn_complete()) {
                        task.await
                    } else {
                        thread.update(cx, |thread, cx| thread.request_cancel(cx)).await;
                        // Let the run report its own idle state first, so this run's outcome
                        // reported below comes after it.
                        task.await.log_err();
                        Err(anyhow!(
                            "The agent is nearing the end of its context window and has been \
                             stopped. You can prompt the thread again to have the agent wrap up \
                             or hand off its work."
                        ))
                    }
                }
            };

            // Results of work the agent left in the background start more turns once
            // this one ends. The run lasts until they are done, and reports how the
            // last of them ended.
            let stopped_by_parent = run.was_stopped_by_parent();
            let response = if stopped_by_parent || response.is_err() {
                response
            } else {
                thread.update(cx, |thread, _| thread.take_background_delivery_outcome());
                wait_for_background_deliveries(&thread, cx).await;
                thread
                    .update(cx, |thread, _| thread.take_background_delivery_outcome())
                    .unwrap_or(response)
            };

            // A newer message from the parent arrived while this run was working. Its
            // run carries on from here and reports for both.
            if run.was_superseded() {
                return Err(anyhow::Error::new(SupersededByNewerMessage));
            }
            // Once a newer run has started, it owns the subagent's registration and
            // state; this run only reports its own result.
            let is_latest_run =
                thread.read_with(cx, |thread, _| thread.is_latest_subagent_run(&run));

            let discard_partial_output = matches!(
                &response,
                Ok(acp_v2::StopReason::Cancelled | acp_v2::StopReason::Refusal)
            );
            let response_stop_reason = response.as_ref().ok().cloned();
            let result = match response {
                Ok(reason) => match reason {
                    acp_v2::StopReason::Cancelled => {
                        if stopped_by_parent {
                            Err(anyhow::Error::new(StoppedByParent))
                        } else {
                            Err(anyhow!("User canceled"))
                        }
                    }
                    acp_v2::StopReason::MaxTokens => Err(anyhow!("The agent reached the maximum number of tokens.")),
                    acp_v2::StopReason::MaxTurnRequests => Err(anyhow!("The agent reached the maximum number of allowed requests between user turns. Try prompting again.")),
                    acp_v2::StopReason::Refusal => Err(anyhow!("The agent refused to process that prompt. Try again.")),
                    acp_v2::StopReason::Error(reason) => Err(match reason.error {
                        Some(error) => anyhow::Error::new(*error),
                        None => anyhow!("Native agent stopped with an error"),
                    }),
                    acp_v2::StopReason::EndTurn => thread.read_with(cx, |thread, _cx| {
                        thread
                            .last_message()
                            .and_then(|message| {
                                let content = message.as_agent_message()?
                                    .content
                                    .iter()
                                    .filter_map(|content| match content {
                                        AgentMessageContent::Text(text) => Some(text.as_str()),
                                        _ => None,
                                    })
                                    .join("\n\n");
                                if content.is_empty() {
                                    None
                                } else {
                                    Some(content)
                                }
                            })
                            .context("No response from subagent")
                    }),
                    _ => Err(anyhow!("Native subagent returned an unsupported stop reason")),
                },
                Err(error) => Err(error),
            };

            // The agent can end its turn while commands or agents it started in the
            // background still run. Their results wake it up and it carries on, so
            // this result is a progress update: the subagent keeps counting as
            // background work of the agent that started it, which can still stop it.
            let left_background_work = is_latest_run
                && result.is_ok()
                && thread.read_with(cx, |thread, _| {
                    thread.has_background_work() && !thread.was_stopped_at_boundary()
                });
            let result = if left_background_work {
                thread.update(cx, |thread, _| thread.set_run_left_background_work(true));
                // A background run says so in the status of the message it sends.
                if in_background {
                    result
                } else {
                    result.map(|output| format!("{output}\n\n{SUBAGENT_STILL_WORKING_NOTE}"))
                }
            } else {
                result
            };

            if is_latest_run {
                parent_thread
                    .update(cx, |parent_thread, cx| {
                        if left_background_work {
                            parent_thread.register_background_subagent(thread.downgrade(), cx)
                        } else if in_background {
                            parent_thread.unregister_background_subagent(&subagent_session_id, cx)
                        } else {
                            parent_thread.unregister_running_subagent(&subagent_session_id, cx)
                        }
                    })
                    .ok();
            }

            let result = if discard_partial_output {
                result
            } else {
                result.map_err(|error| {
                    let partial_output = thread.read_with(cx, |thread, _| thread.subagent_partial_output());
                    if partial_output.is_empty() {
                        anyhow!("{error:#}")
                    } else {
                        anyhow!("{error:#}\n\nPartial subagent output (last 3 messages, up to 4096 characters each):\n\n{partial_output}")
                    }
                })
            };

            // The run's own idle state only says how the model stopped. Report the verdict
            // the parent's tool call gets, so the subagent's cards agree with it.
            let stop_reason = match (&result, response_stop_reason) {
                (Ok(_), Some(reason))
                | (
                    Err(_),
                    Some(
                        reason @ (acp_v2::StopReason::Cancelled
                        | acp_v2::StopReason::MaxTokens
                        | acp_v2::StopReason::MaxTurnRequests
                        | acp_v2::StopReason::Refusal),
                    ),
                ) => reason,
                (result, _) => {
                    let mut error = acp_v2::Error::internal_error();
                    error.message = match result {
                        Ok(_) => "The subagent stopped without a reason".to_string(),
                        Err(error) => error.to_string(),
                    };
                    acp_v2::StopReason::Error(acp_v2::ErrorStopReason::new().error(error))
                }
            };
            // A newer run's turn may be under way already, and must not read as idle.
            // A run that left work in the background has no outcome yet: the run that
            // the work's results start reports it.
            if !is_latest_run || left_background_work {
                return result;
            }
            cx.update(|cx| {
                let entry_count = acp_thread.read(cx).entries().len();
                thread.update(cx, |thread, cx| {
                    thread.record_subagent_outcome(
                        SubagentOutcome {
                            entry_count,
                            stop_reason: stop_reason.clone(),
                        },
                        cx,
                    )
                });
                acp_thread.update(cx, |acp_thread, cx| {
                    acp_thread.update_session_state(
                        acp_v2::StateUpdate::Idle(
                            acp_v2::IdleStateUpdate::new().stop_reason(stop_reason),
                        ),
                        cx,
                    )
                })
            })
            .log_err();

            result
        })
    }
}

pub struct AcpTerminalHandle {
    terminal: Entity<acp_thread::Terminal>,
    _drop_tx: Option<oneshot::Sender<()>>,
}

impl TerminalHandle for AcpTerminalHandle {
    fn id(&self, cx: &AsyncApp) -> Result<acp_v2::TerminalId> {
        Ok(self.terminal.read_with(cx, |term, _cx| term.id().clone()))
    }

    fn wait_for_exit(&self, cx: &AsyncApp) -> Result<Shared<Task<acp_v2::TerminalExitStatus>>> {
        self.terminal
            .read_with(cx, |term, _cx| term.wait_for_exit())
    }

    fn current_output(&self, cx: &AsyncApp) -> Result<ProcessOutput> {
        Ok(self
            .terminal
            .read_with(cx, |term, cx| term.current_output(cx)))
    }

    fn current_output_tail(
        &self,
        max_bytes: Option<usize>,
        cx: &AsyncApp,
    ) -> Result<ProcessOutput> {
        Ok(self
            .terminal
            .read_with(cx, |term, cx| term.current_output_tail(max_bytes, cx)))
    }

    fn kill(&self, cx: &AsyncApp) -> Result<()> {
        cx.update(|cx| {
            self.terminal.update(cx, |terminal, cx| {
                terminal.kill(cx);
            });
        });
        Ok(())
    }

    fn was_stopped_by_user(&self, cx: &AsyncApp) -> Result<bool> {
        Ok(self
            .terminal
            .read_with(cx, |term, _cx| term.was_stopped_by_user()))
    }
}

/// Build the catalog the model sees in its system prompt: filter out hidden
/// (`disable_model_invocation`) skills, then drop the rest if they would push
/// the catalog past the description budget.
///
/// Returns `SkillSummary` values rather than full `Skill`s so that the
/// (potentially ~100KB) skill bodies aren't cloned just to be discarded by
/// `ProjectContext::new`, which only needs the summary fields.
fn select_catalog_skills(skills: &[Skill]) -> (Vec<SkillSummary>, Vec<SkillLoadingIssueData>) {
    let mut kept = Vec::new();
    let mut issues = Vec::new();
    let mut dropped: Vec<&Skill> = Vec::new();
    let mut total_size = 0usize;
    let mut budget_exceeded = false;

    for skill in skills {
        if skill.disable_model_invocation {
            continue;
        }

        let entry_size = skill.name.len() + skill.description.len();
        if !budget_exceeded && total_size.saturating_add(entry_size) <= MAX_SKILL_DESCRIPTIONS_SIZE
        {
            total_size += entry_size;
            kept.push(SkillSummary::from(skill));
        } else {
            // Once any model-invocable skill overflows the budget, stop
            // packing entirely so the cutoff is deterministic by sort order
            // rather than dependent on which skills happen to be small
            // enough to fit in the remaining space.
            budget_exceeded = true;
            dropped.push(skill);
        }
    }

    if !dropped.is_empty() {
        let budget_kb = MAX_SKILL_DESCRIPTIONS_SIZE / 1024;
        let first = dropped[0];
        let message = if dropped.len() == 1 {
            let entry_size = first.name.len() + first.description.len();
            format!(
                "Skill '{}' ({:.1}KB description) was dropped from the catalog because the previous skills already used the entire {}KB description budget.",
                first.name,
                entry_size as f64 / 1024.0,
                budget_kb,
            )
        } else {
            let mut message = format!(
                "{} skills were dropped from the catalog because they exceeded the {}KB description budget:",
                dropped.len(),
                budget_kb,
            );
            for skill in &dropped {
                let entry_size = skill.name.len() + skill.description.len();
                message.push('\n');
                message.push_str(&format!(
                    "- {} ({:.1}KB description)",
                    skill.name,
                    entry_size as f64 / 1024.0,
                ));
            }
            message
        };
        issues.push(SkillLoadingIssueData::catalog_budget_exceeded(
            first.skill_file_path.clone(),
            message,
        ));
    }

    (kept, issues)
}

/// Build a closure that, when called, reads the latest `state.skills`
/// for the given project from the `NativeAgent` and applies
/// project-overrides-global so the `SkillTool` resolves a name to the
/// same entry the model sees in its catalog. Run at invocation time
/// (not thread-build time) so skill changes after thread construction
/// become visible without re-registering the tool.
pub fn skills_resolver_for_project(
    weak_agent: WeakEntity<NativeAgent>,
    project_id: EntityId,
) -> impl Fn(&App) -> Arc<Vec<Skill>> + Send + Sync + 'static {
    move |cx: &App| {
        weak_agent
            .upgrade()
            .and_then(|agent| {
                agent
                    .read(cx)
                    .projects
                    .get(&project_id)
                    .map(|state| Arc::new(apply_skill_overrides(&state.skills)))
            })
            .unwrap_or_else(|| Arc::new(Vec::new()))
    }
}

pub fn skill_body_resolver_for_project(
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
) -> impl Fn(Skill, &mut AsyncApp) -> Task<Result<String>> + Send + Sync + 'static {
    move |skill, cx| match skill.source.clone() {
        SkillSource::ProjectLocal { worktree_id, .. } => {
            let project = project.clone();
            cx.spawn(async move |cx| {
                let worktree_id = WorktreeId::from_usize(worktree_id.0);
                let worktree = project
                    .update(cx, |project, cx| project.worktree_for_id(worktree_id, cx))
                    .context("no such worktree")?;
                expand_project_skills_directories(&worktree, cx).await?;
                let relative_path = worktree.update(cx, |worktree, _cx| {
                    let worktree_root = worktree.abs_path();
                    worktree
                        .path_style()
                        .strip_prefix(&skill.skill_file_path, &worktree_root)
                        .ok()
                        .and_then(|path| RelPath::new(path, worktree.path_style()).ok())
                        .map(|relative_path| relative_path.into_arc())
                        .context("skill file is not inside its worktree")
                })?;

                let buffer = project
                    .update(cx, |project, cx| {
                        project.open_buffer((worktree_id, relative_path), cx)
                    })
                    .await?;
                let content = cx.update(|cx| {
                    // Retries can retain skills after their worktree leaves the catalog.
                    if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
                        let worktree_store = project.read(cx).worktree_store();
                        anyhow::ensure!(
                            trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                                trusted_worktrees.can_trust(&worktree_store, worktree_id, cx)
                            }),
                            "Cannot load a skill from a restricted worktree"
                        );
                    }
                    anyhow::Ok(buffer.read(cx).as_text_snapshot().as_rope().to_string())
                })?;

                read_skill_body_from_content(&skill.skill_file_path, &content).map_err(Into::into)
            })
        }
        SkillSource::Global
            if project.read_with(cx, |project, _| global_skills_are_remote(project)) =>
        {
            let global_skill_files = GlobalSkillFiles::Remote(project.clone());
            cx.spawn(async move |cx| {
                let content = global_skill_files.load(&skill.skill_file_path, cx).await?;
                read_skill_body_from_content(&skill.skill_file_path, &content).map_err(Into::into)
            })
        }
        SkillSource::BuiltIn | SkillSource::Global => {
            let fs = fs.clone();
            cx.background_spawn(async move {
                agent_skills::read_skill_body(fs.as_ref(), &skill.skill_file_path)
                    .await
                    .map_err(Into::into)
            })
        }
    }
}

/// Collect successfully-loaded global and project-local skills into a
/// single list, preserving every entry — even when two skills share a
/// name. The autocomplete popup shows the full list with origin labels
/// so users can tell same-named skills apart; override resolution
/// (project-local wins over global) happens later via
/// [`apply_skill_overrides`] at the boundaries where the model
/// interacts with skills (system-prompt catalog, `SkillTool` lookup,
/// slash-command invocation).
///
/// Global versions of skills will be before the local versions
fn combine_skills(
    global: Vec<Result<Skill, SkillLoadError>>,
    project: impl Iterator<Item = Result<Skill, SkillLoadError>>,
) -> (Vec<Skill>, Vec<SkillLoadError>) {
    // Built-in skills go first (lowest priority) so that global and
    // project-local skills with the same name shadow them.
    let mut skills = builtin_skills();
    let mut errors = Vec::new();
    for result in global.into_iter().chain(project) {
        match result {
            Ok(skill) => skills.push(skill),
            Err(e) => errors.push(e),
        }
    }
    log_skill_conflicts(&skills);
    (skills, errors)
}

/// Emit a warning for each name collision between skills. Called once
/// per skill load (not per query), so the log isn't spammed by repeated
/// catalog rebuilds.
fn log_skill_conflicts(skills: &[Skill]) {
    let mut by_name: HashMap<&str, &Skill> = HashMap::default();
    for skill in skills {
        match by_name.get(skill.name.as_str()) {
            Some(existing) => {
                if skill.source.precedence() > existing.source.precedence() {
                    log::warn!(
                        "Skill '{}' at '{}' overrides skill at '{}' for the model; both appear in the slash-command popup with their source",
                        skill.name,
                        skill.skill_file_path.display(),
                        existing.skill_file_path.display(),
                    );
                    by_name.insert(skill.name.as_str(), skill);
                } else {
                    log::warn!(
                        "Skill '{}' at '{}' conflicts with skill at '{}'; the model will see the first one, but both appear in the slash-command popup with their source",
                        skill.name,
                        skill.skill_file_path.display(),
                        existing.skill_file_path.display(),
                    );
                }
            }
            None => {
                by_name.insert(skill.name.as_str(), skill);
            }
        }
    }
}

/// Project-local skills override same-named global skills. Returns a
/// new list with at most one entry per name. Two skills of the same
/// source colliding (e.g. two globals or two project-locals) keep the
/// first one to match the historical behavior.
///
/// This is the projection of `state.skills` used by everything the
/// model interacts with: the system-prompt catalog, the `SkillTool`'s
/// name resolver, and slash-command invocation. The autocomplete popup
/// deliberately does *not* go through this — it shows the full list so
/// users can see what's shadowed.
fn apply_skill_overrides(skills: &[Skill]) -> Vec<Skill> {
    let mut result: Vec<Skill> = Vec::new();
    // Borrow names from the input slice so the dedup index doesn't
    // need to allocate a `String` per skill. The borrow is valid for
    // the body of the function because `skills` outlives `indices`.
    let mut indices: HashMap<&str, usize> = HashMap::default();
    for skill in skills {
        match indices.get(skill.name.as_str()).copied() {
            Some(idx) => {
                if skill.source.precedence() > result[idx].source.precedence() {
                    result[idx] = skill.clone();
                }
            }
            None => {
                indices.insert(skill.name.as_str(), result.len());
                result.push(skill.clone());
            }
        }
    }
    result
}

#[cfg(test)]
mod internal_tests {
    use std::path::Path;

    use super::*;
    use crate::tests::release_dropped_entities;
    use acp_thread::{AgentConnection, AgentModelGroupName, AgentModelInfo, MentionUri};
    use agent_settings::COMPACTION_PROMPT;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use indoc::formatdoc;
    use language_model::fake_provider::FakeLanguageModelProvider;
    use language_model::{
        CompletionIntent, LanguageModelCompletionError, LanguageModelCompletionEvent,
        LanguageModelName, LanguageModelProviderId, LanguageModelProviderName, Speed,
    };
    use serde_json::json;
    use settings::{LanguageModelProviderSetting, SettingsStore};
    use util::{path, rel_path::rel_path};

    #[gpui::test]
    async fn test_explicit_subagent_model_preserves_configured_settings(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/test"), json!({})).await;
        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs, cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let provider = Arc::new(FakeLanguageModelProvider::new(
            LanguageModelProviderId::from("fake-corp".to_string()),
            LanguageModelProviderName::from("Fake Corp".to_string()),
        ));
        let model = provider.update_model("subagent-model", |model| {
            model.name = LanguageModelName::from("Subagent Model".to_string());
            model.supports_thinking = true;
        });
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider, cx);
            });
        });
        agent.update(cx, |agent, cx| agent.models.refresh_list(cx));

        let mut settings = cx.update(|cx| agent_settings::AgentSettings::get_global(cx).clone());
        settings.subagent_model = Some(LanguageModelSelection {
            provider: LanguageModelProviderSetting("fake-corp".to_string()),
            model: "subagent-model".to_string(),
            enable_thinking: true,
            effort: Some("high".to_string()),
            speed: Some(Speed::Fast),
        });
        cx.update(|cx| agent_settings::AgentSettings::override_global(settings, cx));

        let acp_thread = cx
            .update(|cx| connection.new_session(project, PathList::new(&[Path::new("/test")]), cx))
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let parent_thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });
        let environment = NativeThreadEnvironment {
            agent: agent.downgrade(),
            thread: parent_thread.downgrade(),
            acp_thread: acp_thread.downgrade(),
        };

        let handle = cx
            .update(|cx| {
                environment.create_subagent_thread(
                    "subagent".to_string(),
                    Some(AgentModelId::from("fake-corp/subagent-model".to_string())),
                    cx,
                )
            })
            .unwrap();
        let subagent_thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&handle.id()).unwrap().thread.clone()
        });
        subagent_thread.read_with(cx, |thread, _| {
            assert_eq!(thread.model().map(|model| model.id()), Some(model.id()));
            assert!(thread.thinking_enabled());
            assert_eq!(thread.thinking_effort(), Some(&"high".to_string()));
            // The fake model does not support fast mode, so the configured speed is
            // intentionally filtered while the model selection is applied.
            assert_eq!(thread.speed(), None);
        });
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    async fn test_native_terminal_tool_releases_pty_resources(cx: &mut TestAppContext) {
        use feature_flags::FeatureFlagAppExt as _;

        init_test(cx);
        cx.executor().allow_parking();
        cx.update(|cx| {
            cx.update_flags(true, vec!["sandboxing".to_string()]);
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Confirm;
            settings.tool_permissions.tools.remove(TerminalTool::NAME);
            settings.sandbox_permissions = agent_settings::SandboxPermissions::default();
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let temp_dir = tempfile::tempdir().expect("create terminal working directory");
        let fs = fs::RealFs::new(None, cx.executor());
        let project = Project::test(fs.clone(), [temp_dir.path()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs, cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let acp_thread = cx
            .update(|cx| {
                connection.new_session(project.clone(), PathList::new(&[temp_dir.path()]), cx)
            })
            .await
            .expect("create native agent session");
        let session_id = acp_thread.read_with(cx, |thread, _cx| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let environment = Rc::new(NativeThreadEnvironment {
            agent: agent.downgrade(),
            thread: thread.downgrade(),
            acp_thread: acp_thread.downgrade(),
        });

        #[allow(clippy::arc_with_non_send_sync)]
        let tool = Arc::new(SandboxedTerminalTool::new(project, environment));
        let (event_stream, mut receiver) = ToolCallEventStream::test();
        let task = cx.update(|cx| {
            tool.run(
                ToolInput::resolved(SandboxedTerminalToolInput {
                    command: "read -r line </dev/tty".to_string(),
                    cd: temp_dir.path().to_string_lossy().into_owned(),
                    ..Default::default()
                }),
                event_stream,
                cx,
            )
        });

        let authorization = receiver.expect_authorization().await;
        authorization
            .response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp_v2::PermissionOptionId::new("allow"),
                acp_v2::PermissionOptionKind::AllowOnce,
            ))
            .expect("authorization response should send");

        let update = receiver.expect_update_fields().await;
        let terminal_id = update
            .content
            .value()
            .into_iter()
            .flatten()
            .find_map(|content| match content {
                acp_v2::ToolCallContent::Terminal(terminal) => Some(terminal.terminal_id.clone()),
                _ => None,
            })
            .expect("terminal tool should announce its real terminal");
        let historical_terminal = acp_thread
            .read_with(cx, |thread, _cx| thread.terminal(terminal_id.clone()))
            .expect("terminal should remain available while the tool call is running")
            .read_with(cx, |terminal, _cx| terminal.inner().clone());
        assert!(
            historical_terminal.read_with(cx, |terminal, _cx| terminal.has_active_pty_resources()),
            "the full terminal tool path should create a real PTY"
        );

        historical_terminal.update(cx, |terminal, _cx| terminal.input(b"\n".to_vec()));

        let result = task.await.expect("native terminal tool call succeeds");
        assert_eq!(result, "Command executed successfully.");
        assert!(
            historical_terminal.read_with(cx, |terminal, _cx| {
                terminal.is_pty() && terminal.pid_getter().is_some()
            }),
            "completed terminal history should retain PTY process metadata"
        );
        assert!(
            !historical_terminal.read_with(cx, |terminal, _cx| terminal.has_active_pty_resources()),
            "completed terminal history should not retain active PTY resources"
        );

        cx.run_until_parked();
        assert!(
            acp_thread.read_with(cx, |thread, _cx| thread.terminal(terminal_id).is_err()),
            "the full terminal tool call should release its terminal from the ACP thread"
        );
        assert!(
            !historical_terminal.read_with(cx, |terminal, _cx| terminal.has_active_pty_resources()),
            "releasing the ACP terminal should keep PTY resources released"
        );
    }

    fn make_global_skill(name: &str, description: &str) -> Skill {
        Skill {
            name: name.to_string(),
            description: description.to_string(),
            source: SkillSource::Global,
            directory_path: PathBuf::from(format!("/home/user/.agents/skills/{name}")),
            skill_file_path: PathBuf::from(format!("/home/user/.agents/skills/{name}/SKILL.md")),
            load_warnings: Vec::new(),
            disable_model_invocation: false,
            embedded_body: None,
        }
    }

    async fn setup_native_agent_session(
        cx: &mut TestAppContext,
    ) -> (
        Rc<NativeAgentConnection>,
        Entity<NativeAgent>,
        Entity<Project>,
        Entity<AcpThread>,
    ) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({ "a": {} })).await;
        let project = Project::test(fs.clone(), [Path::new("/a")], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs, cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let acp_thread = cx
            .update(|cx| {
                connection.clone().new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();

        (connection, agent, project, acp_thread)
    }

    fn native_thread_for_session(
        agent: &Entity<NativeAgent>,
        session_id: &acp_v2::SessionId,
        cx: &App,
    ) -> Entity<Thread> {
        agent.read_with(cx, |agent, _cx| {
            agent.sessions.get(session_id).unwrap().thread.clone()
        })
    }

    fn request_texts_after_system(
        messages: &[language_model::LanguageModelRequestMessage],
    ) -> Vec<String> {
        messages
            .iter()
            .skip(1)
            .map(language_model::LanguageModelRequestMessage::string_contents)
            .collect()
    }

    #[gpui::test]
    async fn test_native_stop_does_not_wait_for_uncooperative_tool(cx: &mut TestAppContext) {
        use crate::tests::test_tools::DelayTool;
        use language_model::{LanguageModelToolUse, LanguageModelToolUseInput};

        let fake = init_test(cx);
        let database = cx
            .update(|cx| ThreadsDatabase::connect(cx))
            .await
            .expect("connect threads database");
        let tool_use_id: language_model::LanguageModelToolUseId = "held".into();
        let stored_result = |snapshot: &DbThread| {
            snapshot
                .messages
                .iter()
                .enumerate()
                .find_map(|(index, message)| {
                    let result = message.as_agent_message()?.tool_results.get(&tool_use_id)?;
                    Some((index, result.is_error, result.text_contents()))
                })
        };
        for rewind in [false, true] {
            let (connection, agent, _project, acp_thread) = setup_native_agent_session(cx).await;
            let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
            let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
            let model = fake.model("fake");
            cx.update(|cx| {
                let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
                for profile in settings.profiles.values_mut() {
                    profile.tools.insert(DelayTool::NAME.into(), true);
                }
                agent_settings::AgentSettings::override_global(settings, cx);
            });
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread.add_tool(DelayTool);
                thread.set_title("Stable title".into(), cx);
            });
            let (receipt, completion) = cx.update(|cx| {
                connection.submit_native(session_id.clone(), Some(vec!["first".into()]), cx)
            });
            receipt.await.expect("first accepted");
            let first_message_id = thread
                .read_with(cx, |thread, _| thread.last_user_message_id())
                .expect("first user");
            cx.run_until_parked();
            let request = fake
                .pending_completions_for(&model)
                .pop()
                .expect("first reaches model");
            fake.send_event(
                &model,
                &request,
                LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                    id: tool_use_id.clone(),
                    name: DelayTool::NAME.into(),
                    raw_input: r#"{"ms":10000}"#.into(),
                    input: LanguageModelToolUseInput::Json(json!({"ms": 10000})),
                    is_input_complete: true,
                    thought_signature: None,
                }),
            );
            fake.end_stream(&model, &request);
            cx.run_until_parked();
            acp_thread.read_with(cx, |thread, _| {
                assert!(
                    thread.entries().iter().any(|entry| matches!(
                        entry,
                        acp_thread::AgentThreadEntry::ToolCall(call)
                            if call.status() == acp_thread::ToolCallStatus::InProgress
                    )),
                    "tool must start before cancellation"
                );
            });

            cx.update(|cx| connection.cancel(&session_id, cx))
                .expect("cancellation succeeds");
            cx.run_until_parked();
            assert_eq!(
                completion
                    .now_or_never()
                    .expect("Stop must not wait for the tool result")
                    .expect("driver settled")
                    .expect("cancelled"),
                acp_v2::StopReason::Cancelled
            );
            if rewind {
                acp_thread
                    .update(cx, |thread, cx| thread.rewind(first_message_id.clone(), cx))
                    .await
                    .expect("rewind old owner before its result arrives");
            }

            let (receipt, completion) = cx.update(|cx| {
                connection.submit_native(session_id.clone(), Some(vec!["next".into()]), cx)
            });
            receipt
                .await
                .expect("next accepted before held tool returns");
            cx.run_until_parked();
            let request = fake
                .pending_completions_for(&model)
                .pop()
                .expect("next reaches model before held tool returns");
            fake.send_text(&model, &request, "next ");
            cx.run_until_parked();
            agent.read_with(cx, |agent, cx| {
                let session = agent.sessions.get(&session_id).expect("active session");
                assert!(
                    session.can_skip_save_while_streaming(cx),
                    "the successor's save key must settle before the late result"
                );
                assert!(session.pending_save.lock().is_none());
            });
            let saved_before_result = database
                .load_thread(session_id.clone())
                .await
                .expect("load thread before late result")
                .expect("persisted thread");
            assert_eq!(saved_before_result.title, "Stable title");
            assert!(saved_before_result.detailed_summary.is_none());
            let owner_index =
                stored_result(&saved_before_result).map(|(index, is_error, output)| {
                    assert!(is_error);
                    assert_eq!(output, "Tool canceled by user");
                    index
                });
            assert_eq!(owner_index.is_some(), !rewind);
            cx.executor().advance_clock(Duration::from_secs(10));
            cx.run_until_parked();
            thread.read_with(cx, |thread, _| {
                assert!(
                    thread.is_streaming_message(),
                    "old cancellation cleanup must not flush the successor's partial"
                );
                let message = thread
                    .last_received_or_pending_message()
                    .expect("successor assistant message");
                assert!(
                    message
                        .as_agent_message()
                        .expect("assistant message")
                        .tool_results
                        .is_empty(),
                    "late tool results must not be inserted into the successor's native history"
                );
            });
            let persisted = database
                .load_thread(session_id.clone())
                .await
                .expect("load thread after late result")
                .expect("persisted thread");
            assert_eq!(persisted.title, saved_before_result.title);
            assert!(persisted.detailed_summary.is_none());
            assert_eq!(persisted.messages.len(), saved_before_result.messages.len());
            assert!(
                completion.clone().now_or_never().is_none(),
                "the successor must remain pending during the database check"
            );
            assert_eq!(
                stored_result(&persisted),
                owner_index.map(|index| (index, false, "Ding".to_owned())),
                "late output must be persisted only while its original owner is retained"
            );
            assert_eq!(
                fake.pending_completions_for(&model)
                    .iter()
                    .filter(|request| request.thread_id == Some(session_id.to_string()))
                    .count(),
                1,
                "old cancellation cleanup must not start another request"
            );
            fake.send_text(&model, &request, "response");
            fake.end_stream(&model, &request);
            assert_eq!(
                completion
                    .await
                    .expect("next driver settled")
                    .expect("done"),
                acp_v2::StopReason::EndTurn
            );
            acp_thread.read_with(cx, |thread, cx| {
                let markdown = thread.to_markdown(cx);
                assert!(markdown.contains("next response"));
                assert!(!markdown.contains("Ding"));
            });
        }
    }

    #[gpui::test]
    async fn test_native_cancel_withdraws_pending_acceptance(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (connection, agent, _project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));

        // Match an already-signalled interrupt winning before the receipt task
        // has run, rather than cancelling a provider that has already started.
        let (submission, helper, cancellation, helper_id) = cx.update(|cx| {
            let submission = acp_thread.update(cx, |thread, cx| {
                thread.send(vec!["withdrawn receipt".into()], cx)
            });
            let helper = connection.send_and_wait_for_completion(
                acp_thread.clone(),
                vec!["withdrawn helper".into()],
                cx,
            );
            let helper_id = acp_thread.read(cx).latest_submission_id().expect("helper");
            assert_eq!(
                acp_thread.read(cx).foreground_activity(),
                acp_thread::ForegroundActivity::Idle
            );
            let cancellation = acp_thread.update(cx, |thread, cx| thread.cancel(cx));
            (submission, helper, cancellation, helper_id)
        });
        let submission_id = submission.id;
        cx.run_until_parked();
        cancellation.await.expect("cancellation succeeds");
        assert!(
            submission
                .await
                .expect("withdrawn receipt settles")
                .is_none()
        );
        assert_eq!(
            helper.await.expect("withdrawn helper settles"),
            acp_v2::StopReason::Cancelled
        );
        assert!(fake.pending_completions().is_empty());
        acp_thread.read_with(cx, |thread, _| {
            for id in [submission_id, helper_id] {
                assert!(matches!(
                    thread.submission(id).expect("retained cancellation").state,
                    acp_thread::SubmissionState::Cancelled
                ));
            }
            assert!(thread.entries().is_empty());
        });
        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert!(
            !saved
                .messages
                .iter()
                .any(|message| matches!(message.as_ref(), Message::User(_)))
        );

        let accepted = cx.update(|cx| {
            connection.send_and_wait_for_completion(
                acp_thread.clone(),
                vec!["accepted then cancelled".into()],
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(fake.pending_completions_for(&model).len(), 1);
        let cancellation = acp_thread.update(cx, |thread, cx| thread.cancel(cx));
        cancellation.await.expect("cancellation succeeds");
        assert_eq!(
            accepted.await.expect("accepted execution cancelled"),
            acp_v2::StopReason::Cancelled
        );

        let later = cx.update(|cx| {
            connection.send_and_wait_for_completion(
                acp_thread.clone(),
                vec!["later prompt".into()],
                cx,
            )
        });
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("later submission reaches provider");
        assert!(
            request_texts_after_system(&request.messages)
                .iter()
                .all(|text| !text.contains("withdrawn"))
        );
        fake.send_text(&model, &request, "done");
        fake.end_stream(&model, &request);
        assert_eq!(
            later.await.expect("later execution completes"),
            acp_v2::StopReason::EndTurn
        );
    }

    #[gpui::test]
    async fn test_native_e2e_helper_waits_for_turn(cx: &mut TestAppContext) {
        use agent_servers::e2e_tests::send_and_wait_for_turn;

        let fake = init_test(cx);
        let (_connection, agent, _project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));

        let mut completion = send_and_wait_for_turn(&acp_thread, vec!["hello".into()], cx);
        cx.run_until_parked();
        assert!(
            (&mut completion).now_or_never().is_none(),
            "acceptance must not complete the E2E helper"
        );
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("model request");
        fake.send_text(&model, &request, "hello from the fake model");
        fake.end_stream(&model, &request);
        completion
            .await
            .expect("reported stop completes the helper");
        acp_thread.read_with(cx, |thread, cx| {
            assert!(thread.to_markdown(cx).contains("hello from the fake model"));
        });

        let weak_thread = acp_thread.downgrade();
        drop(acp_thread);
        cx.run_until_parked();
        assert!(
            !weak_thread.is_upgradable(),
            "the helper must not retain the thread"
        );
    }

    #[gpui::test]
    async fn test_native_receipt_outlives_completion_observer(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (connection, agent, _project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        let content = vec!["retained prompt".into()];
        let (receipt, completion) = cx.update(|cx| {
            let (receipt, completion) =
                connection.submit_native(session_id.clone(), Some(content.clone()), cx);
            let receipt = acp_thread.update(cx, |thread, cx| {
                thread.submit_receipt(content.clone(), receipt, cx)
            });
            (receipt, completion)
        });
        let receipt = receipt.await.expect("acceptance precedes model completion");
        let Some(acp_thread::SubmissionResponse::Accepted(receipt)) = receipt else {
            panic!("native submission returns only acceptance");
        };
        thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread
                    .last_user_message_id()
                    .expect("retained user")
                    .message_id(),
                receipt.message_id
            );
        });
        acp_thread.read_with(cx, |thread, _| {
            assert!(matches!(
                thread.foreground_state(),
                Some(acp_v2::StateUpdate::Running(_))
            ));
        });
        drop(completion);
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("driver remains owned");
        let invalid = acp_v2::ContentBlock::Other(acp_v2::OtherContentBlock::new(
            "_future",
            Default::default(),
        ));
        acp_thread
            .update(cx, |thread, cx| thread.send(vec![invalid], cx))
            .await
            .expect_err("invalid follow-up must not cancel accepted work");
        fake.send_text(&model, &request, "done");
        fake.end_stream(&model, &request);
        cx.run_until_parked();
        acp_thread.read_with(cx, |thread, _| {
            assert!(
                matches!(thread.foreground_state(), Some(acp_v2::StateUpdate::Idle(idle))
                if idle.stop_reason == Some(acp_v2::StopReason::EndTurn))
            );
        });
    }

    #[gpui::test]
    async fn test_native_follow_up_serializes_and_retry_reuses_message(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (connection, agent, _project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        let (first_receipt, first_completion) = cx.update(|cx| {
            connection.submit_native(session_id.clone(), Some(vec!["first".into()]), cx)
        });
        let first_receipt = first_receipt.await.expect("first accepted");
        cx.run_until_parked();
        let (second_receipt, second_completion) = cx.update(|cx| {
            connection.submit_native(session_id.clone(), Some(vec!["follow-up".into()]), cx)
        });
        let second_receipt = second_receipt
            .await
            .expect("follow-up accepted after old cleanup");
        assert_eq!(
            first_completion
                .await
                .expect("first driver completed")
                .expect("cancelled"),
            acp_v2::StopReason::Cancelled
        );
        assert!(second_completion.peek().is_none());
        cx.run_until_parked();
        cx.update(|cx| connection.cancel(&session_id, cx))
            .expect("cancellation succeeds");
        assert_eq!(
            second_completion
                .await
                .expect("second driver completed")
                .expect("cancelled"),
            acp_v2::StopReason::Cancelled
        );
        let retry_receipt = acp_thread
            .update(cx, |thread, cx| thread.retry(cx))
            .await
            .expect("retry accepted");
        let Some(acp_thread::SubmissionResponse::Accepted(retry_receipt)) = retry_receipt else {
            panic!("retry returns acceptance");
        };
        assert_eq!(retry_receipt.message_id, second_receipt.message_id);
        cx.run_until_parked();
        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert_eq!(
            saved
                .messages
                .iter()
                .filter_map(|message| match message.as_ref() {
                    Message::User(user) => Some(user.id.message_id()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec![first_receipt.message_id, second_receipt.message_id]
        );
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("retry reaches model");
        fake.send_text(&model, &request, "retried");
        fake.end_stream(&model, &request);
        cx.run_until_parked();
        acp_thread.read_with(cx, |thread, cx| {
            assert!(
                matches!(thread.foreground_state(), Some(acp_v2::StateUpdate::Idle(idle))
                if idle.stop_reason == Some(acp_v2::StopReason::EndTurn))
            );
            assert!(thread.to_markdown(cx).contains("retried"));
        });
    }

    #[gpui::test]
    async fn test_native_compact_empty_and_repeated_markers_are_noops(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (connection, agent, _project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        thread.update(cx, |thread, cx| thread.set_model(fake.model("fake"), cx));
        for _ in 0..2 {
            let (receipt, completion) = cx.update(|cx| {
                connection.submit_native(session_id.clone(), Some(vec!["/compact".into()]), cx)
            });
            let receipt = receipt.await.expect("compact accepted");
            assert_eq!(
                completion.await.expect("driver completed").expect("noop"),
                acp_v2::StopReason::EndTurn
            );
            let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
            let Some(Message::User(marker)) = saved.messages.last().map(|message| message.as_ref())
            else {
                panic!("compact retains the accepted empty marker");
            };
            assert_eq!(marker.id.message_id(), receipt.message_id);
            assert!(marker.content.is_empty());
            assert!(fake.pending_completions().is_empty());
        }
    }

    fn setup_native_prompt_server(
        project: &Entity<Project>,
        cx: &mut TestAppContext,
    ) -> mpsc::UnboundedReceiver<oneshot::Sender<serde_json::Value>> {
        use context_server::types::{Request, requests};
        use project::project_settings::{ContextServerSettings, ProjectSettings};

        struct PromptJsonRequest;
        impl Request for PromptJsonRequest {
            type Params = context_server::types::PromptsGetParams;
            type Response = serde_json::Value;
            const METHOD: &'static str = "prompts/get";
        }
        let server_name = "native-prompts";
        cx.update(|cx| {
            let mut settings = ProjectSettings::get_global(cx).clone();
            settings.context_servers.insert(
                server_name.into(),
                ContextServerSettings::Stdio {
                    enabled: true,
                    remote: false,
                    command: context_server::ContextServerCommand {
                        path: "somebinary".into(),
                        args: Vec::new(),
                        env: None,
                        timeout: None,
                    },
                },
            );
            ProjectSettings::override_global(settings, cx);
        });
        let (requests_sender, requests_receiver) = mpsc::unbounded();
        let transport = context_server::test::create_fake_transport(server_name, cx.executor())
            .on_request::<requests::Initialize, _>(move |_params| async move {
                serde_json::from_value(json!({
                    "protocolVersion": context_server::types::LATEST_PROTOCOL_VERSION,
                    "serverInfo": {"name": server_name, "version": "1.0.0"},
                    "capabilities": {"prompts": {}}
                }))
                .expect("initialize response")
            })
            .on_request::<requests::PromptsList, _>(|_params| async {
                context_server::types::PromptsListResponse {
                    prompts: vec![context_server::types::Prompt {
                        name: "prepare".into(),
                        title: None,
                        description: None,
                        arguments: None,
                    }],
                    next_cursor: None,
                    meta: None,
                }
            })
            .on_request::<PromptJsonRequest, _>(move |_params| {
                let requests_sender = requests_sender.clone();
                async move {
                    let (response_sender, response_receiver) = oneshot::channel();
                    requests_sender
                        .unbounded_send(response_sender)
                        .expect("prompt request");
                    response_receiver.await.expect("prompt response")
                }
            });
        let server_store = project.read_with(cx, |project, _| project.context_server_store());
        server_store.update(cx, |store, cx| {
            store.start_server(
                Arc::new(context_server::ContextServer::new(
                    ContextServerId(server_name.into()),
                    Arc::new(transport),
                )),
                cx,
            );
        });
        cx.run_until_parked();
        requests_receiver
    }

    async fn assert_failed_native_command_context(
        command: &str,
        reload: bool,
        cx: &mut TestAppContext,
    ) {
        let fake = init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let mut requests = setup_native_prompt_server(&project, cx);
        agent.update(cx, |agent, _| {
            agent
                .projects
                .get_mut(&project.entity_id())
                .expect("project state")
                .skills = Arc::new(vec![make_global_skill("missing-skill", "Missing skill")]);
        });
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        let content = vec![command.into()];
        let (receipt, completion) =
            cx.update(|cx| connection.submit_native(session_id.clone(), Some(content), cx));
        let receipt = receipt.await.expect("command accepted");
        if command == "/native-prompts.prepare" {
            requests
                .next()
                .await
                .expect("fetch prompt")
                .send(json!({"malformed": true}))
                .expect("malformed response");
        }
        completion
            .await
            .expect("driver completed")
            .expect_err("command preparation fails");
        assert!(fake.pending_completions().is_empty());
        let accepted_id = thread
            .read_with(cx, |thread, _| thread.last_user_message_id())
            .expect("accepted command retained");
        assert_eq!(accepted_id.message_id(), receipt.message_id);

        let (acp_thread, thread) = if reload {
            drop(thread);
            drop(acp_thread);
            release_dropped_entities(cx);
            agent.read_with(cx, |agent, _| {
                assert!(!agent.sessions.contains_key(&session_id));
            });
            let acp_thread = agent
                .update(cx, |agent, cx| {
                    agent.open_thread(session_id.clone(), project.clone(), cx)
                })
                .await
                .expect("reload failed command");
            let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
            thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
            let (retry, completion) =
                cx.update(|cx| connection.submit_native(session_id.clone(), None, cx));
            assert_eq!(
                retry.await.expect("reloaded retry accepted").message_id,
                receipt.message_id
            );
            cx.run_until_parked();
            let request = fake
                .pending_completions_for(&model)
                .pop()
                .expect("reloaded retry resumes retained history");
            assert!(
                !request_texts_after_system(&request.messages)
                    .iter()
                    .any(|text| text.contains(command)),
                "reload retry must not send an unprepared command to the model"
            );
            cx.update(|cx| connection.cancel(&session_id, cx))
                .expect("cancellation succeeds");
            completion
                .await
                .expect("retry driver completed")
                .expect("retry cancelled");
            (acp_thread, thread)
        } else {
            (acp_thread, thread)
        };
        let (receipt, completion) = cx.update(|cx| {
            connection.submit_native(
                session_id.clone(),
                Some(vec!["ordinary follow-up".into()]),
                cx,
            )
        });
        receipt.await.expect("follow-up accepted");
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("follow-up reaches model");
        let expected_context = if reload {
            vec!["Continue where you left off", "ordinary follow-up"]
        } else {
            vec!["ordinary follow-up"]
        };
        assert_eq!(
            request_texts_after_system(&request.messages),
            expected_context,
            "failed preparation must not contaminate a subsequent model prompt"
        );
        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert!(
            matches!(saved.messages.first().map(|message| message.as_ref()),
            Some(Message::User(marker)) if marker.id == accepted_id && marker.content.is_empty()),
            "the receipt and rewind target remain retained without unprepared provider content"
        );
        acp_thread.read_with(cx, |thread, cx| {
            assert!(thread.can_rewind_to(Some(&accepted_id), cx));
        });
        fake.send_text(&model, &request, "done");
        fake.end_stream(&model, &request);
        completion
            .await
            .expect("follow-up driver completed")
            .expect("follow-up completed");
    }

    #[gpui::test]
    async fn test_native_failed_mcp_follow_up_context(cx: &mut TestAppContext) {
        assert_failed_native_command_context("/native-prompts.prepare", false, cx).await;
    }

    #[gpui::test]
    async fn test_native_failed_mcp_reload_context(cx: &mut TestAppContext) {
        assert_failed_native_command_context("/native-prompts.prepare", true, cx).await;
    }

    #[gpui::test]
    async fn test_native_rewind_cancels_pending_mcp_prompt(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let mut requests = setup_native_prompt_server(&project, cx);
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        thread.update(cx, |thread, cx| thread.set_model(fake.model("fake"), cx));
        let (receipt, completion) = cx.update(|cx| {
            connection.submit_native(
                session_id.clone(),
                Some(vec!["/native-prompts.prepare".into()]),
                cx,
            )
        });
        receipt.await.expect("command accepted");
        // Holding the prompt response keeps the turn before model startup.
        let prompt_response = requests.next().await.expect("fetch prompt");
        let message_id = thread
            .read_with(cx, |thread, _| thread.last_user_message_id())
            .expect("accepted command retained");
        acp_thread
            .update(cx, |thread, cx| thread.rewind(message_id.clone(), cx))
            .await
            .expect("rewind accepted message");
        if prompt_response
            .send(json!({
                "messages": [{"role": "user", "content": {"type": "text", "text": "prepared"}}]
            }))
            .is_err()
        {
            log::debug!("Rewind already dropped the pending prompt fetch");
        }
        cx.run_until_parked();
        assert!(
            fake.pending_completions().is_empty(),
            "rewind must fence startup"
        );
        assert!(!thread.read_with(cx, |thread, _| thread.has_user_message(&message_id)));
        assert_eq!(
            completion.await.expect("settled").expect("cancelled"),
            acp_v2::StopReason::Cancelled
        );
    }

    #[gpui::test]
    async fn test_native_failed_skill_follow_up_context(cx: &mut TestAppContext) {
        assert_failed_native_command_context("/:missing-skill do work", false, cx).await;
    }

    #[gpui::test]
    async fn test_native_failed_skill_reload_context(cx: &mut TestAppContext) {
        assert_failed_native_command_context("/:missing-skill do work", true, cx).await;
    }

    #[gpui::test]
    async fn test_native_mcp_retry_and_display_rows_use_retained_ids(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let mut requests = setup_native_prompt_server(&project, cx);
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        let (receipt, completion) = cx.update(|cx| {
            connection.submit_native(
                session_id.clone(),
                Some(vec!["/native-prompts.prepare".into()]),
                cx,
            )
        });
        let receipt = receipt.await.expect("MCP command accepted");
        requests
            .next()
            .await
            .expect("fetch prompt")
            .send(json!({"malformed": true}))
            .expect("malformed response");
        completion
            .await
            .expect("driver completed")
            .expect_err("prompt fetch response invalid");

        let server_store = project.read_with(cx, |project, _| project.context_server_store());
        server_store.update(cx, |store, cx| {
            store
                .stop_server(&ContextServerId("native-prompts".into()), cx)
                .expect("stop server");
        });
        cx.run_until_parked();
        let (retry, completion) =
            cx.update(|cx| connection.submit_native(session_id.clone(), None, cx));
        assert_eq!(
            retry.await.expect("disconnected retry accepted").message_id,
            receipt.message_id
        );
        assert!(
            completion
                .await
                .expect("driver completed")
                .expect_err("server disconnected")
                .to_string()
                .contains("Context server not found")
        );
        assert!(
            fake.pending_completions().is_empty(),
            "a missing prompt catalog must not turn retry into a literal model prompt"
        );
        requests = setup_native_prompt_server(&project, cx);
        let (retry, completion) =
            cx.update(|cx| connection.submit_native(session_id.clone(), None, cx));
        assert_eq!(
            retry.await.expect("retry accepted").message_id,
            receipt.message_id
        );
        requests
            .next()
            .await
            .expect("retry fetches prompt again")
            .send(json!({"messages": [
                {"role": "assistant", "content": {"type": "text", "text": "prepared opening"}},
                {"role": "user", "content": {"type": "text", "text": "first expanded user"}},
                {"role": "assistant", "content": {"type": "text", "text": "prepared answer"}},
                {"role": "user", "content": {"type": "text", "text": "second expanded user"}}
            ]}))
            .expect("expanded prompt response");
        cx.run_until_parked();
        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        let provider_ids = saved
            .messages
            .iter()
            .filter_map(|message| match message.as_ref() {
                Message::User(user) => Some(user.id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            provider_ids.len(),
            3,
            "accepted header and two expanded users"
        );
        assert_eq!(provider_ids.iter().collect::<HashSet<_>>().len(), 3);
        assert_eq!(
            provider_ids.first().expect("accepted header").message_id(),
            receipt.message_id
        );
        assert!(
            matches!(saved.messages.first().map(|message| message.as_ref()),
            Some(Message::User(header)) if header.content.is_empty())
        );
        let displayed_ids = acp_thread.read_with(cx, |thread, cx| {
            thread
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    acp_thread::AgentThreadEntry::UserMessage(message) if message.indented => {
                        assert!(thread.can_rewind_to(message.client_id.as_ref(), cx));
                        message.client_id.clone()
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(
            displayed_ids.as_slice(),
            provider_ids.get(1..).expect("expanded provider ids"),
            "every editable display row has its actual provider rewind target"
        );
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("expanded prompt reaches model");
        assert_eq!(
            request
                .messages
                .iter()
                .skip(1)
                .map(|message| (message.role, message.string_contents()))
                .collect::<Vec<_>>(),
            vec![
                (language_model::Role::Assistant, "prepared opening".into()),
                (language_model::Role::User, "first expanded user".into()),
                (language_model::Role::Assistant, "prepared answer".into()),
                (language_model::Role::User, "second expanded user".into()),
            ],
            "the empty accepted header must not reorder the assistant-first MCP expansion"
        );
        fake.send_text(&model, &request, "done");
        fake.end_stream(&model, &request);
        assert_eq!(
            completion
                .await
                .expect("driver completed")
                .expect("expanded"),
            acp_v2::StopReason::EndTurn
        );

        let (retry, completion) =
            cx.update(|cx| connection.submit_native(session_id.clone(), None, cx));
        assert_eq!(
            retry.await.expect("prepared retry accepted").message_id,
            receipt.message_id
        );
        cx.run_until_parked();
        assert!(
            requests.next().now_or_never().is_none(),
            "prepared history retry must not fetch or inject the prompt again"
        );
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("expanded history resumes");
        fake.send_text(&model, &request, "resumed");
        fake.end_stream(&model, &request);
        completion
            .await
            .expect("driver completed")
            .expect("resumed");
        acp_thread
            .update(cx, |thread, cx| {
                thread.rewind(
                    displayed_ids.first().expect("first display row").clone(),
                    cx,
                )
            })
            .await
            .expect("expanded first row remains a valid edit/regenerate rewind target");
        let rewound = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert_eq!(
            rewound.messages.len(),
            2,
            "rewind retains the header and prior MCP assistant"
        );
        assert!(
            matches!(rewound.messages.first().map(|message| message.as_ref()),
            Some(Message::User(header)) if header.id.message_id() == receipt.message_id && header.content.is_empty())
        );
        assert_eq!(
            rewound.messages.get(1).map(|message| message.role()),
            Some(language_model::Role::Assistant)
        );
        thread.read_with(cx, |thread, _| {
            assert!(displayed_ids.iter().all(|id| !thread.has_user_message(id)));
        });
    }

    #[gpui::test]
    async fn test_native_skill_retry_prepares_once_after_body_read_failure(
        cx: &mut TestAppContext,
    ) {
        let fake = init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        cx.run_until_parked();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        let mut skill = make_global_skill("retry-skill", "Retry skill");
        skill.directory_path = PathBuf::from("/a/retry-skill");
        skill.skill_file_path = skill.directory_path.join("SKILL.md");
        fs.create_dir(&skill.directory_path)
            .await
            .expect("skill directory");
        agent.update(cx, |agent, _| {
            agent
                .projects
                .get_mut(&project.entity_id())
                .expect("project state")
                .skills = Arc::new(vec![skill.clone()]);
        });

        let (receipt, completion) = cx.update(|cx| {
            connection.submit_native(
                session_id.clone(),
                Some(vec!["/:retry-skill do work".into()]),
                cx,
            )
        });
        let receipt = receipt.await.expect("skill accepted before body read");
        assert!(
            completion
                .await
                .expect("driver completed")
                .expect_err("missing body")
                .to_string()
                .contains("Failed to read skill body")
        );
        agent.update(cx, |agent, _| {
            agent
                .projects
                .get_mut(&project.entity_id())
                .expect("project state")
                .skills = Arc::new(Vec::new());
        });
        fs.write(
            &skill.skill_file_path,
            b"---\nname: retry-skill\ndescription: Retry skill\n---\n\nrestored instructions",
        )
        .await
        .expect("restore skill body");
        let (retry, completion) =
            cx.update(|cx| connection.submit_native(session_id.clone(), None, cx));
        assert_eq!(
            retry.await.expect("retry accepted").message_id,
            receipt.message_id
        );
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("prepared skill reaches model");
        let texts = request_texts_after_system(&request.messages);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("restored instructions") && text.contains("do work"))
        );
        assert!(!texts.iter().any(|text| text.contains("/:retry-skill")));
        cx.update(|cx| connection.cancel(&session_id, cx))
            .expect("cancellation succeeds");
        assert_eq!(
            completion
                .await
                .expect("driver completed")
                .expect("cancelled"),
            acp_v2::StopReason::Cancelled
        );

        fs.remove_file(&skill.skill_file_path, Default::default())
            .await
            .expect("remove body after preparation");
        let (retry, completion) =
            cx.update(|cx| connection.submit_native(session_id.clone(), None, cx));
        assert_eq!(
            retry.await.expect("prepared retry accepted").message_id,
            receipt.message_id
        );
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("prepared history resumes without body read");
        assert!(
            request_texts_after_system(&request.messages)
                .iter()
                .any(|text| text.contains("restored instructions"))
        );
        fake.send_text(&model, &request, "done");
        fake.end_stream(&model, &request);
        assert_eq!(
            completion
                .await
                .expect("driver completed")
                .expect("resumed"),
            acp_v2::StopReason::EndTurn
        );
        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert_eq!(
            saved
                .messages
                .iter()
                .filter(|message| matches!(message.as_ref(), Message::User(_)))
                .count(),
            1
        );
    }

    #[gpui::test]
    async fn test_native_compact_retry_repeats_cancelled_and_failed_compaction(
        cx: &mut TestAppContext,
    ) {
        let fake = init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread
                .push_acp_user_block(
                    ClientUserMessageId::new(),
                    vec!["old user".into()],
                    project.read(cx).path_style(cx),
                    cx,
                )
                .expect("old user");
            thread
                .push_acp_agent_block("old answer".into(), cx)
                .expect("old answer");
        });
        let (receipt, completion) = cx.update(|cx| {
            connection.submit_native(session_id.clone(), Some(vec!["/compact".into()]), cx)
        });
        let receipt = receipt.await.expect("compact accepted");
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("compaction starts");
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        cx.update(|cx| connection.cancel(&session_id, cx))
            .expect("cancellation succeeds");
        assert_eq!(
            completion
                .await
                .expect("driver completed")
                .expect("cancelled"),
            acp_v2::StopReason::Cancelled
        );

        let (retry, completion) =
            cx.update(|cx| connection.submit_native(session_id.clone(), None, cx));
        assert_eq!(
            retry.await.expect("retry accepted").message_id,
            receipt.message_id
        );
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("retry compacts instead of resuming");
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        fake.end_stream(&model, &request);
        completion
            .await
            .expect("driver completed")
            .expect_err("empty summary");

        let (retry, completion) =
            cx.update(|cx| connection.submit_native(session_id.clone(), None, cx));
        assert_eq!(
            retry
                .await
                .expect("failed compact retry accepted")
                .message_id,
            receipt.message_id
        );
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("failed compact retries summary");
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        assert_eq!(
            request_texts_after_system(&request.messages),
            vec![
                "old user".to_string(),
                "old answer".to_string(),
                COMPACTION_PROMPT.to_string()
            ]
        );
        fake.send_text(&model, &request, "retained context");
        fake.end_stream(&model, &request);
        assert_eq!(
            completion
                .await
                .expect("driver completed")
                .expect("compacted"),
            acp_v2::StopReason::EndTurn
        );
        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert_eq!(saved.messages.iter().filter(|message| matches!(message.as_ref(), Message::User(user) if user.id.message_id() == receipt.message_id)).count(), 1);

        let (retry, completion) =
            cx.update(|cx| connection.submit_native(session_id.clone(), None, cx));
        assert_eq!(
            retry
                .await
                .expect("completed compact retry accepted")
                .message_id,
            receipt.message_id
        );
        assert_eq!(
            completion
                .await
                .expect("driver completed")
                .expect("already compacted"),
            acp_v2::StopReason::EndTurn
        );
    }

    #[gpui::test]
    async fn test_native_skill_command_releases_while_waiting_for_permission(
        cx: &mut TestAppContext,
    ) {
        use language_model::{LanguageModelToolUse, LanguageModelToolUseInput};

        let fake = init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        cx.run_until_parked();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        fs.write(Path::new("/a/file.txt"), b"retained")
            .await
            .expect("test file");
        let model = fake.model("fake");
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Confirm;
            settings.tool_permissions.tools.clear();
            agent_settings::AgentSettings::override_global(settings, cx);
        });
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        let mut skill = make_global_skill("release-skill", "Release skill");
        skill.embedded_body = Some("Do the requested work");
        agent.update(cx, |agent, _| {
            agent
                .projects
                .get_mut(&project.entity_id())
                .expect("project state")
                .skills = Arc::new(vec![skill]);
        });
        let (receipt, completion) = cx.update(|cx| {
            connection.submit_native(session_id.clone(), Some(vec!["/:release-skill".into()]), cx)
        });
        receipt.await.expect("skill accepted");
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("skill reaches model");
        let input = json!({"path": "a/file.txt"});
        fake.send_event(
            &model,
            &request,
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                id: "delete".into(),
                name: DeletePathTool::NAME.into(),
                raw_input: input.to_string(),
                input: LanguageModelToolUseInput::Json(input),
                is_input_complete: true,
                thought_signature: None,
            }),
        );
        fake.end_stream(&model, &request);
        cx.run_until_parked();
        assert!(acp_thread.read_with(cx, |thread, _| thread.is_waiting_for_confirmation()));
        let weak_thread = acp_thread.downgrade();
        drop(acp_thread);
        release_dropped_entities(cx);
        assert!(
            weak_thread.upgrade().is_none(),
            "command must not retain the last AcpThread owner"
        );
        assert!(agent.read_with(cx, |agent, _| !agent.sessions.contains_key(&session_id)));
        assert!(
            thread.read_with(cx, |thread, _| thread.is_turn_complete()),
            "release cancels model even with retained native Thread"
        );
        assert!(
            completion.await.is_err(),
            "release drops the Session-owned driver"
        );
    }

    #[gpui::test]
    async fn test_native_prompt_rejects_unknown_content_before_dispatch(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let unknown = acp_v2::ContentBlock::Other(acp_v2::OtherContentBlock::new(
            "_future",
            agent_client_protocol::schema::IndexMap::from([(
                "payload".into(),
                json!("private-payload"),
            )]),
        ));

        for text in ["ordinary prompt", "/compact"] {
            let content = vec![text.into(), unknown.clone()];
            assert!(connection.validate_prompt_content(&content).is_err());
            let error = acp_thread
                .update(cx, |thread, cx| thread.send(content, cx))
                .await
                .expect_err("unsupported content must not reach command dispatch or the model");
            assert!(error.to_string().contains("Native agent does not support"));
            assert!(!error.to_string().contains("private-payload"));
        }
        thread.update(cx, |thread, cx| {
            let path_style = project.read(cx).path_style(cx);
            assert!(
                thread
                    .push_acp_user_block(
                        ClientUserMessageId::new(),
                        ["valid prefix".into(), unknown.clone()],
                        path_style,
                        cx,
                    )
                    .is_err()
            );
            assert!(thread.push_acp_agent_block(unknown, cx).is_err());
            assert!(thread.is_empty());
        });
        assert!(acp_thread.read_with(cx, |thread, _| thread.entries().is_empty()));
        assert!(fake.pending_completions().is_empty());
    }

    #[gpui::test]
    async fn test_native_skill_prompt_preserves_v2_attachment_source(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (_connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        cx.run_until_parked();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        let mut skill = make_global_skill("test-skill", "Test skill");
        skill.embedded_body = Some("skill instructions");
        agent.update(cx, |agent, _| {
            agent
                .projects
                .get_mut(&project.entity_id())
                .expect("project state")
                .skills = Arc::new(vec![skill]);
        });
        let prompt = vec![
            acp_v2::ContentBlock::Text(
                acp_v2::TextContent::new("/:test-skill  keep\nformatting").meta(
                    acp_v2::Meta::from_iter([("source".into(), json!({"raw": true}))]),
                ),
            ),
            acp_v2::ContentBlock::ResourceLink(
                acp_v2::ResourceLink::new("attachment", "https://example.com/raw%20path")
                    .icons(vec![acp_v2::Icon::new("https://example.com/icon.svg")]),
            ),
            acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                acp_v2::EmbeddedResourceResource::TextResourceContents(
                    acp_v2::TextResourceContents::new("attached text", "custom://raw/source").meta(
                        acp_v2::Meta::from_iter([("nested".into(), json!([null, true]))]),
                    ),
                ),
            )),
        ];
        let send = acp_thread.update(cx, |thread, cx| thread.send(prompt.clone(), cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();
        let request = fake
            .pending_completions_for(&model)
            .pop()
            .expect("skill reaches model");
        thread.read_with(cx, |thread, _| {
            let Some(Message::User(message)) = thread.last_message() else {
                panic!("skill should inject one model-context user message");
            };
            assert!(matches!(message.content.first(), Some(UserMessageContent::Text(text)) if text.contains("skill instructions")));
            assert_eq!(message.content.get(1), Some(&UserMessageContent::Text(" keep\nformatting".into())));
            assert!(matches!(message.content.get(3), Some(UserMessageContent::Text(text)) if text.contains("attached text")));
        });
        acp_thread.read_with(cx, |thread, _| {
            let Some(acp_thread::AgentThreadEntry::UserMessage(message)) = thread.entries().first()
            else {
                panic!("skill prompt should retain its source");
            };
            assert_eq!(message.content.source_blocks(), prompt.as_slice());
        });
        fake.send_text(&model, &request, "done");
        fake.end_stream(&model, &request);
        send.await.expect("skill prompt should complete");
        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert_eq!(
            saved
                .messages
                .iter()
                .filter(|message| matches!(message.as_ref(), Message::User(_)))
                .count(),
            1,
            "skill expansion must reuse the accepted provider message"
        );
    }

    #[gpui::test]
    async fn test_compact_command_is_available(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        let connection = NativeAgentConnection(agent.clone());
        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection.clone()).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let commands = acp_thread.read(cx).available_commands();

            assert_eq!(
                commands,
                &[acp_v2::AvailableCommand::Command(
                    acp_v2::Command::new(
                        COMPACT_COMMAND_NAME,
                        "Summarize the conversation so far to free up context",
                    )
                    .meta(acp_thread::meta_with_command_category(
                        acp_thread::CommandCategory::Native,
                    ))
                )],
            );
        });
    }

    #[gpui::test]
    async fn test_compact_prompt_routes_to_manual_compaction(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = cx.update(|cx| acp_thread.read(cx).session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");
        let old_message_id = ClientUserMessageId::new();

        cx.update(|cx| {
            let path_style = project.read(cx).path_style(cx);
            thread.update(cx, |thread, cx| {
                thread.set_model(model.clone(), cx);
                thread
                    .push_acp_user_block(
                        old_message_id,
                        [acp_v2::ContentBlock::from("old user")],
                        path_style,
                        cx,
                    )
                    .expect("user content should be supported");
                thread
                    .push_acp_agent_block("old assistant".into(), cx)
                    .expect("agent content should be supported");
            });
        });

        let prompt_task = cx.update(|cx| {
            connection.send_and_wait_for_completion(acp_thread.clone(), vec!["/compact".into()], cx)
        });
        cx.run_until_parked();

        let request = fake.pending_completions().pop().unwrap();
        assert_eq!(
            request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        assert_eq!(
            request_texts_after_system(&request.messages),
            vec![
                "old user".to_string(),
                "old assistant".to_string(),
                COMPACTION_PROMPT.to_string(),
            ]
        );

        let compaction_id = acp_thread.read_with(cx, |thread, _| {
            let Some(acp_thread::AgentThreadEntry::ContextCompaction(compaction)) =
                thread.entries().last()
            else {
                panic!("native compaction should create an ACP-visible entry");
            };
            assert!(thread.is_compacting());
            assert!(compaction.is_in_progress());
            compaction.id.clone()
        });

        fake.send_text(&model, &request, "retained ");
        cx.run_until_parked();
        acp_thread.read_with(cx, |thread, cx| {
            let Some(acp_thread::AgentThreadEntry::ContextCompaction(compaction)) =
                thread.entries().last()
            else {
                panic!("native compaction entry should remain in the timeline");
            };
            assert!(compaction.is_in_progress());
            assert_eq!(
                compaction
                    .summary
                    .blocks()
                    .next()
                    .map(|block| block.to_markdown(cx)),
                Some("retained ")
            );
        });
        fake.send_text(&model, &request, "context");
        fake.end_stream(&model, &request);
        cx.run_until_parked();
        prompt_task
            .await
            .expect("native compaction should complete");
        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert_eq!(
            saved.messages.iter().filter(
                |message| matches!(message.as_ref(), Message::User(user) if user.content.is_empty()),
            ).count(),
            1,
            "successful compaction must not duplicate the accepted marker"
        );
        acp_thread.read_with(cx, |thread, cx| {
            let Some(acp_thread::AgentThreadEntry::ContextCompaction(compaction)) =
                thread.entries().last()
            else {
                panic!("completed native compaction should remain in the timeline");
            };
            assert_eq!(compaction.id, compaction_id);
            assert!(!thread.is_compacting());
            assert_eq!(
                compaction.status,
                acp_thread::ContextCompactionStatus::Completed
            );
            assert_eq!(
                compaction
                    .summary
                    .blocks()
                    .next()
                    .map(|block| block.to_markdown(cx)),
                Some("retained context")
            );
        });

        agent.update(cx, |agent, cx| agent.save_thread(thread.clone(), cx));
        cx.run_until_parked();
        drop(thread);
        drop(acp_thread);
        release_dropped_entities(cx);
        let restored = cx
            .update(|cx| {
                connection.clone().load_session(
                    session_id,
                    project,
                    PathList::new(&[Path::new("/a")]),
                    None,
                    cx,
                )
            })
            .await
            .expect("compacted native session should reload");
        cx.run_until_parked();
        restored.read_with(cx, |thread, cx| {
            let compactions = thread
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    acp_thread::AgentThreadEntry::ContextCompaction(compaction) => Some(compaction),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let [compaction] = compactions.as_slice() else {
                panic!("replay should restore exactly one compaction");
            };
            assert_eq!(
                compaction.status,
                acp_thread::ContextCompactionStatus::Completed
            );
            assert!(!thread.is_compacting());
            assert_eq!(
                compaction
                    .summary
                    .blocks()
                    .next()
                    .map(|block| block.to_markdown(cx)),
                Some("retained context")
            );
        });
    }

    #[gpui::test]
    async fn test_load_session_restores_caller_title_only_without_saved_title(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let database = cx
            .update(|cx| ThreadsDatabase::connect(cx))
            .await
            .expect("thread database should connect");

        let untitled_session_id = acp_v2::SessionId::new("untitled");
        let mut untitled_thread = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        untitled_thread.title = SharedString::default();
        database
            .save_thread(
                untitled_session_id.clone(),
                untitled_thread,
                PathList::new(&[Path::new("/a")]),
            )
            .await
            .expect("untitled thread should save");

        let titled_session_id = acp_v2::SessionId::new("titled");
        let mut titled_thread = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        titled_thread.title = "Saved title".into();
        database
            .save_thread(
                titled_session_id.clone(),
                titled_thread,
                PathList::new(&[Path::new("/a")]),
            )
            .await
            .expect("titled thread should save");

        let restored_untitled = cx
            .update(|cx| {
                connection.clone().load_session(
                    untitled_session_id.clone(),
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    Some("Sidebar title".into()),
                    cx,
                )
            })
            .await
            .expect("untitled thread should load");
        cx.run_until_parked();
        restored_untitled.read_with(cx, |thread, _| {
            assert_eq!(thread.title(), Some("Sidebar title".into()));
            assert!(thread.has_provisional_title());
        });
        // The restored title is display-only, so it must not be written back
        // as the native thread's own title.
        let native_untitled =
            cx.update(|cx| native_thread_for_session(&agent, &untitled_session_id, cx));
        native_untitled.read_with(cx, |thread, _| assert_eq!(thread.title(), None));

        let restored_titled = cx
            .update(|cx| {
                connection.load_session(
                    titled_session_id,
                    project,
                    PathList::new(&[Path::new("/a")]),
                    Some("Stale title".into()),
                    cx,
                )
            })
            .await
            .expect("titled thread should load");
        cx.run_until_parked();
        restored_titled.read_with(cx, |thread, _| {
            assert_eq!(thread.title(), Some("Saved title".into()));
            assert!(!thread.has_provisional_title());
        });
    }

    #[gpui::test]
    async fn test_load_session_replays_provider_native_compaction(cx: &mut TestAppContext) {
        init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let mut saved_thread = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        saved_thread.messages.push(Arc::new(Message::Compaction(
            CompactionInfo::ProviderNative {
                provider: LanguageModelProviderId::from("openai".to_string()),
                items: vec![json!({"type": "compaction", "encrypted_content": "opaque state"})],
            },
        )));
        let restored_session_id = acp_v2::SessionId::new("provider-native-compaction");
        let database = cx
            .update(|cx| ThreadsDatabase::connect(cx))
            .await
            .expect("thread database should connect");
        database
            .save_thread(
                restored_session_id.clone(),
                saved_thread,
                PathList::new(&[Path::new("/a")]),
            )
            .await
            .expect("provider-native compaction should save");

        let restored = cx
            .update(|cx| {
                connection.load_session(
                    restored_session_id,
                    project,
                    PathList::new(&[Path::new("/a")]),
                    None,
                    cx,
                )
            })
            .await
            .expect("provider-native compaction should load");
        cx.run_until_parked();
        restored.read_with(cx, |thread, _| {
            let Some(acp_thread::AgentThreadEntry::ContextCompaction(compaction)) =
                thread.entries().last()
            else {
                panic!("provider-native replay should create a compaction entry");
            };
            assert_eq!(
                compaction.status,
                acp_thread::ContextCompactionStatus::Completed
            );
            assert!(compaction.summary.source_blocks().is_empty());
            assert!(!thread.is_compacting());
        });
    }

    #[gpui::test]
    async fn test_retried_auto_compaction_terminalizes_each_attempt(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let (connection, agent, _project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = cx.update(|cx| acp_thread.read(cx).session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("fake");

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.auto_compact = agent_settings::AutoCompactSettings {
                enabled: true,
                threshold: agent_settings::AutoCompactThreshold::Percentage(0.5),
            };
            agent_settings::AgentSettings::override_global(settings, cx);
            thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        });

        let first_prompt = cx.update(|cx| {
            connection.send_and_wait_for_completion(acp_thread.clone(), vec!["old user".into()], cx)
        });
        cx.run_until_parked();

        let first_request = fake
            .pending_completions()
            .pop()
            .expect("first user prompt should start a model request");
        fake.send_event(
            &model,
            &first_request,
            LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
                input_tokens: 750_000,
                ..Default::default()
            }),
        );
        fake.send_text(&model, &first_request, "old assistant");
        fake.end_stream(&model, &first_request);
        cx.run_until_parked();
        first_prompt
            .await
            .expect("first user prompt should complete");

        let second_prompt = cx.update(|cx| {
            connection.send_and_wait_for_completion(acp_thread.clone(), vec!["new user".into()], cx)
        });
        cx.run_until_parked();

        let first_compaction_request = fake
            .pending_completions()
            .pop()
            .expect("token threshold should start automatic compaction");
        assert_eq!(
            first_compaction_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        fake.send_error(
            &model,
            &first_compaction_request,
            LanguageModelCompletionError::from_provider_response(
                language_model::ANTHROPIC_PROVIDER_NAME,
                None,
                Some("rate_limit_error".to_string()),
                "Rate limit exceeded".to_string(),
                Some(Duration::ZERO),
                language_model::ProviderErrorCategory::RateLimit,
            ),
        );
        fake.end_stream(&model, &first_compaction_request);
        cx.run_until_parked();

        let second_compaction_request = fake
            .pending_completions()
            .pop()
            .expect("retryable error should start another compaction attempt");
        assert_eq!(
            second_compaction_request.intent,
            Some(CompletionIntent::ThreadContextSummarization)
        );
        acp_thread.read_with(cx, |thread, _cx| {
            let statuses = thread
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    acp_thread::AgentThreadEntry::ContextCompaction(compaction) => {
                        Some(compaction.status.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                statuses,
                [
                    acp_thread::ContextCompactionStatus::Failed,
                    acp_thread::ContextCompactionStatus::InProgress,
                ]
            );
            assert!(thread.is_compacting());
        });

        fake.send_text(&model, &second_compaction_request, "summary");
        fake.end_stream(&model, &second_compaction_request);
        cx.run_until_parked();

        acp_thread.read_with(cx, |thread, _cx| {
            let statuses = thread
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    acp_thread::AgentThreadEntry::ContextCompaction(compaction) => {
                        Some(compaction.status.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                statuses,
                [
                    acp_thread::ContextCompactionStatus::Failed,
                    acp_thread::ContextCompactionStatus::Completed,
                ]
            );
            assert!(
                !thread.is_compacting(),
                "a successful retry must not leave an older attempt in progress"
            );
        });

        let final_request = fake
            .pending_completions()
            .pop()
            .expect("successful compaction should continue the user turn");
        assert_eq!(final_request.intent, Some(CompletionIntent::UserPrompt));
        fake.send_text(&model, &final_request, "new assistant");
        fake.end_stream(&model, &final_request);
        cx.run_until_parked();
        second_prompt
            .await
            .expect("user prompt should complete after the compaction retry");
    }

    #[gpui::test]
    async fn test_native_compaction_cancellation_is_bridged_before_stop(cx: &mut TestAppContext) {
        let fake = init_test(cx);

        for (scenario, cancel_before_first_poll, partial_summary) in [
            ("before first poll", true, None),
            ("after initial update", false, None),
            (
                "after partial summary",
                false,
                Some("retained partial summary"),
            ),
        ] {
            let (_connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
            let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
            let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
            let model = fake.model("fake");

            cx.update(|cx| {
                let path_style = project.read(cx).path_style(cx);
                thread.update(cx, |thread, cx| {
                    thread.set_model(model.clone(), cx);
                    thread
                        .push_acp_user_block(
                            ClientUserMessageId::new(),
                            [acp_v2::ContentBlock::from("old user")],
                            path_style,
                            cx,
                        )
                        .expect("user content should be supported");
                    thread
                        .push_acp_agent_block("old assistant".into(), cx)
                        .expect("agent content should be supported");
                });
            });

            let (response_stream, cancellation_task) = if cancel_before_first_poll {
                thread.update(cx, |thread, cx| {
                    let response_stream = thread
                        .compact(ClientUserMessageId::new(), cx)
                        .expect("manual compaction should start");
                    let cancellation_task = thread.cancel(cx);
                    (response_stream, cancellation_task)
                })
            } else {
                let response_stream = thread
                    .update(cx, |thread, cx| {
                        thread.compact(ClientUserMessageId::new(), cx)
                    })
                    .expect("manual compaction should start");
                cx.run_until_parked();

                let request = fake
                    .pending_completions()
                    .pop()
                    .expect("manual compaction should reach the model");
                if let Some(partial_summary) = partial_summary {
                    fake.send_text(&model, &request, partial_summary);
                    cx.run_until_parked();
                }

                fake.send_event(
                    &model,
                    &request,
                    LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
                        input_tokens: 1234,
                        ..Default::default()
                    }),
                );
                let cancellation_task = thread.update(cx, |thread, cx| {
                    let cancellation = thread.cancel(cx);
                    thread.prepare_local_turn(cx);
                    cancellation
                });
                (response_stream, cancellation_task)
            };
            cancellation_task.await;
            thread.read_with(cx, |thread, _| {
                assert_eq!(
                    thread.cumulative_token_usage(),
                    language_model::TokenUsage::default(),
                    "{scenario}: queued compaction usage must not apply after cancellation"
                );
            });

            let response = cx
                .update(|cx| {
                    NativeAgentConnection::handle_thread_events(
                        response_stream,
                        acp_thread.downgrade(),
                        Some(agent.downgrade()),
                        cx,
                    )
                })
                .await
                .expect("canceled compaction events should be bridged");
            assert_eq!(response, acp_v2::StopReason::Cancelled, "{scenario}");

            acp_thread.read_with(cx, |thread, cx| {
                let compactions = thread
                    .entries()
                    .iter()
                    .filter_map(|entry| match entry {
                        acp_thread::AgentThreadEntry::ContextCompaction(compaction) => {
                            Some(compaction)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();

                if cancel_before_first_poll {
                    assert!(
                        compactions.is_empty(),
                        "{scenario}: cancellation before the task's first poll must not create a late compaction"
                    );
                    assert!(!thread.is_compacting(), "{scenario}");
                    return;
                }

                let [compaction] = compactions.as_slice() else {
                    panic!("{scenario}: expected exactly one visible compaction");
                };
                assert_eq!(
                    compaction.status,
                    acp_thread::ContextCompactionStatus::Canceled,
                    "{scenario}"
                );
                assert!(!thread.is_compacting(), "{scenario}");
                assert_eq!(
                    compaction
                        .summary
                        .blocks()
                        .next()
                        .map(|block| block.to_markdown(cx)),
                    partial_summary,
                    "{scenario}"
                );
            });
        }
    }

    #[gpui::test]
    async fn test_native_tool_names_survive_reused_ids_and_reload(cx: &mut TestAppContext) {
        use language_model::{LanguageModelToolUse, LanguageModelToolUseInput};

        let fake = init_test(cx);
        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let model = fake.model("thread");
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        fs.write(Path::new("/a/file.txt"), b"retained file contents")
            .await
            .expect("test file should be written");
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.tool_permissions.default = settings::ToolPermissionMode::Allow;
            settings.tool_permissions.tools.clear();
            agent_settings::AgentSettings::override_global(settings, cx);
            thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
        });

        for tool_name in ["read_file", "unavailable_tool"] {
            let prompt_task = cx.update(|cx| {
                connection.send_and_wait_for_completion(
                    acp_thread.clone(),
                    vec!["use a tool".into()],
                    cx,
                )
            });
            cx.run_until_parked();
            let request = fake
                .pending_completions_for(&model)
                .pop()
                .expect("user prompt should reach the model");
            let input = json!({"path": "a/file.txt"});
            fake.send_event(
                &model,
                &request,
                LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                    id: "reused_id".into(),
                    name: tool_name.into(),
                    raw_input: input.to_string(),
                    input: LanguageModelToolUseInput::Json(input),
                    is_input_complete: true,
                    thought_signature: None,
                }),
            );
            fake.end_stream(&model, &request);
            cx.run_until_parked();
            let request = fake
                .pending_completions_for(&model)
                .pop()
                .expect("tool result should reach the model");
            assert_eq!(request.intent, Some(CompletionIntent::ToolResults));
            fake.send_text(&model, &request, "done");
            fake.end_stream(&model, &request);
            cx.run_until_parked();
            prompt_task.await.expect("native tool turn should complete");
        }

        let tool_names = |thread: &AcpThread| {
            thread
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    acp_thread::AgentThreadEntry::ToolCall(tool_call) => Some((
                        tool_call.id.clone(),
                        tool_call.tool_name.clone(),
                        std::mem::discriminant(&tool_call.status()),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let live_tool_names = acp_thread.read_with(cx, |thread, _| tool_names(thread));
        let [
            (read_file_id, read_file_name, read_file_status),
            (unavailable_id, unavailable_name, unavailable_status),
        ] = live_tool_names.as_slice()
        else {
            panic!("native turns should produce two distinct ACP tool calls");
        };
        assert_ne!(read_file_id, unavailable_id);
        assert_eq!(read_file_name.as_deref(), Some("read_file"));
        assert_eq!(
            *read_file_status,
            std::mem::discriminant(&acp_thread::ToolCallStatus::Completed)
        );
        assert_eq!(unavailable_name.as_deref(), Some("unavailable_tool"));
        assert_eq!(
            *unavailable_status,
            std::mem::discriminant(&acp_thread::ToolCallStatus::Failed)
        );

        drop(thread);
        drop(acp_thread);
        release_dropped_entities(cx);

        let restored = cx
            .update(|cx| {
                connection.clone().load_session(
                    session_id,
                    project,
                    PathList::new(&[Path::new("/a")]),
                    None,
                    cx,
                )
            })
            .await
            .expect("native tool session should reload");
        cx.run_until_parked();
        assert_eq!(
            restored.read_with(cx, |thread, _| tool_names(thread)),
            live_tool_names
        );
    }

    #[gpui::test]
    async fn test_threads_flushed_to_database_on_app_quit(cx: &mut TestAppContext) {
        init_test(cx);

        let (connection, agent, project, acp_thread) = setup_native_agent_session(cx).await;
        let session_id = cx.update(|cx| acp_thread.read(cx).session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));

        // A second session whose thread stays empty must be skipped by the
        // quit flush rather than persisted as an empty row.
        let empty_acp_thread = cx
            .update(|cx| {
                connection.clone().new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();
        let empty_session_id = cx.update(|cx| empty_acp_thread.read(cx).session_id().clone());

        // Give the first thread content so it's no longer an empty draft, plus
        // an in-progress draft prompt that the flush must capture.
        cx.update(|cx| {
            let path_style = project.read(cx).path_style(cx);
            thread.update(cx, |thread, cx| {
                thread
                    .push_acp_user_block(
                        ClientUserMessageId::new(),
                        [acp_v2::ContentBlock::from("hello from the user")],
                        path_style,
                        cx,
                    )
                    .expect("user content should be supported");
            });
            acp_thread.update(cx, |acp_thread, cx| {
                acp_thread.set_draft_prompt(
                    Some(vec![acp_v2::ContentBlock::from("draft in progress")]),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        // Reproduce the orphaned state from the bug: the sidebar metadata and
        // serialized panel still reference the session, but the per-session
        // async content save never landed, so the content row is absent.
        let database = cx.update(|cx| ThreadsDatabase::connect(cx)).await.unwrap();
        database.delete_thread(session_id.clone()).await.unwrap();
        assert!(
            database
                .load_thread(session_id.clone())
                .await
                .unwrap()
                .is_none(),
            "precondition: content row should be missing before the quit flush"
        );

        // Quit through the real shutdown path so the `on_app_quit`
        // registration is exercised, not just the flush itself.
        cx.update(|cx| cx.shutdown());

        let restored = database
            .load_thread(session_id.clone())
            .await
            .unwrap()
            .expect("thread content should be persisted to the database on quit");
        assert_eq!(
            restored.messages.len(),
            1,
            "the user message should survive the quit flush"
        );
        assert_eq!(
            restored.draft_prompt,
            Some(vec![acp_v2::ContentBlock::from("draft in progress")]),
            "the current draft prompt should be captured by the quit flush"
        );
        assert!(
            database
                .load_thread(empty_session_id)
                .await
                .unwrap()
                .is_none(),
            "empty threads should not be persisted by the quit flush"
        );
    }

    #[test]
    fn test_ambiguous_mcp_prompt_names() {
        // Reserving the built-in `/compact` forces a same-named MCP prompt to be
        // server-qualified so it stays reachable; unique names stay bare.
        let ambiguous = ambiguous_mcp_prompt_names([COMPACT_COMMAND_NAME], ["compact", "deploy"]);
        assert!(ambiguous.contains("compact"));
        assert!(!ambiguous.contains("deploy"));

        // Without the reservation, a unique MCP prompt is left bare.
        let ambiguous = ambiguous_mcp_prompt_names([], ["compact", "deploy"]);
        assert!(ambiguous.is_empty());

        // Two MCP prompts sharing a name are both qualified regardless of
        // reservation.
        let ambiguous = ambiguous_mcp_prompt_names([], ["dup", "dup", "unique"]);
        assert!(ambiguous.contains("dup"));
        assert!(!ambiguous.contains("unique"));
    }

    #[test]
    fn test_qualified_compact_commands_are_not_native_compact() {
        let unqualified_blocks = [acp_v2::ContentBlock::from("/compact")];
        let unqualified = Command::parse(&unqualified_blocks).unwrap();
        assert!(unqualified.is_unqualified("compact"));

        let mcp_blocks = [acp_v2::ContentBlock::from("/server.compact")];
        let mcp_qualified = Command::parse(&mcp_blocks).unwrap();
        assert_eq!(mcp_qualified.prompt_name, "compact");
        assert_eq!(mcp_qualified.explicit_server_id, Some("server"));
        assert!(!mcp_qualified.is_unqualified("compact"));

        let skill_blocks = [acp_v2::ContentBlock::from("/:compact")];
        let skill_qualified = Command::parse(&skill_blocks).unwrap();
        assert_eq!(skill_qualified.prompt_name, "compact");
        assert_eq!(skill_qualified.skill_scope, Some(""));
        assert!(!skill_qualified.is_unqualified("compact"));
    }

    #[test]
    fn test_mcp_prompt_content_preserves_annotations() {
        let content = json!({
            "type": "resource",
            "resource": {"uri": "file:///raw%20path.md", "mimeType": "text/markdown"},
            "annotations": {"audience": ["user", "assistant"], "priority": 0.75}
        });
        let block = mcp_message_content_to_acp_content_block(
            serde_json::from_value(content).expect("MCP resource should deserialize"),
        );
        assert_eq!(
            serde_json::to_value(block).expect("v2 resource link should serialize"),
            json!({
                "type": "resource_link",
                "name": "file:///raw%20path.md",
                "uri": "file:///raw%20path.md",
                "mimeType": "text/markdown",
                "annotations": {"audience": ["user", "assistant"], "priority": 0.75}
            }),
        );
    }

    fn make_project_skill(name: &str, description: &str, worktree: &str) -> Skill {
        Skill {
            name: name.to_string(),
            description: description.to_string(),
            source: SkillSource::ProjectLocal {
                worktree_id: SkillScopeId(1),
                worktree_root_name: worktree.into(),
            },
            directory_path: PathBuf::from(format!("/{worktree}/.agents/skills/{name}")),
            skill_file_path: PathBuf::from(format!("/{worktree}/.agents/skills/{name}/SKILL.md")),
            load_warnings: Vec::new(),
            disable_model_invocation: false,
            embedded_body: None,
        }
    }

    fn make_builtin_skill(name: &str, description: &str) -> Skill {
        Skill {
            name: name.to_string(),
            description: description.to_string(),
            source: SkillSource::BuiltIn,
            directory_path: PathBuf::from(format!("/builtin/{name}")),
            skill_file_path: PathBuf::from(format!("/builtin/{name}/SKILL.md")),
            load_warnings: Vec::new(),
            disable_model_invocation: false,
            embedded_body: Some("built-in body"),
        }
    }

    /// Filter to only user-defined (non-built-in) skills for test assertions.
    fn user_skills(skills: &[Skill]) -> Vec<&Skill> {
        skills
            .iter()
            .filter(|s| !matches!(s.source, SkillSource::BuiltIn))
            .collect()
    }

    #[test]
    fn test_combine_skills_keeps_every_entry_for_autocomplete() {
        // The autocomplete popup needs both same-named entries so the
        // source label can disambiguate them. `combine_skills` must not
        // drop the global when a project-local shares its name.
        let global = make_global_skill("review", "Global review");
        let project = make_project_skill("review", "Project review", "project");

        let (skills, errors) = combine_skills(vec![Ok(global)], vec![Ok(project)].into_iter());

        assert!(errors.is_empty());
        let user = user_skills(&skills);
        assert_eq!(user.len(), 2);
        assert!(matches!(user[0].source, SkillSource::Global));
        assert!(matches!(user[1].source, SkillSource::ProjectLocal { .. }));
    }

    #[test]
    fn test_apply_skill_overrides_project_wins_over_global() {
        // The model-facing projection collapses the same name to a
        // single entry, with the project-local winning. This is what
        // `select_catalog_skills`, `SkillTool`, and the slash-command
        // resolver all see.
        let global = make_global_skill("review", "Global review");
        let project = make_project_skill("review", "Project review", "project");

        let resolved = apply_skill_overrides(&[global, project]);

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].description, "Project review");
        assert!(matches!(
            resolved[0].source,
            SkillSource::ProjectLocal { .. }
        ));
    }

    #[test]
    fn test_apply_skill_overrides_same_source_collision_keeps_first() {
        // Two globals (or two project-locals from different worktrees)
        // colliding don't have a clear winner; preserve the historical
        // "first one wins" behavior.
        let first = make_global_skill("review", "First");
        let second = make_global_skill("review", "Second");

        let resolved = apply_skill_overrides(&[first, second]);

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].description, "First");
    }

    #[test]
    fn test_apply_skill_overrides_global_wins_over_builtin() {
        // A global skill with the same name as a built-in must shadow
        // the built-in in the model-facing projection, regardless of
        // iteration order.
        let built_in = make_builtin_skill("create-skill", "Built-in version");
        let global = make_global_skill("create-skill", "User override");

        let resolved = apply_skill_overrides(&[built_in, global]);

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].description, "User override");
        assert!(matches!(resolved[0].source, SkillSource::Global));
    }

    #[test]
    fn test_apply_skill_overrides_project_wins_over_builtin() {
        let built_in = make_builtin_skill("create-skill", "Built-in version");
        let project = make_project_skill("create-skill", "Project override", "my-project");

        let resolved = apply_skill_overrides(&[built_in, project]);

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].description, "Project override");
        assert!(matches!(
            resolved[0].source,
            SkillSource::ProjectLocal { .. }
        ));
    }

    #[test]
    fn test_apply_skill_overrides_project_wins_over_builtin_and_global() {
        // All three sources present — the project-local must win and
        // both lower-precedence entries must be dropped from the
        // model-facing projection.
        let built_in = make_builtin_skill("create-skill", "Built-in");
        let global = make_global_skill("create-skill", "Global");
        let project = make_project_skill("create-skill", "Project", "my-project");

        let resolved = apply_skill_overrides(&[built_in, global, project]);

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].description, "Project");
    }

    #[test]
    fn test_apply_skill_overrides_preserves_unique_skills() {
        let global_a = make_global_skill("alpha", "a");
        let global_b = make_global_skill("beta", "b");
        let project_c = make_project_skill("gamma", "c", "project");

        let resolved = apply_skill_overrides(&[global_a, global_b, project_c]);

        assert_eq!(resolved.len(), 3);
        let names: Vec<&str> = resolved.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta", "gamma"]);
    }

    #[test]
    fn test_skill_source_scope_prefix_and_matches_scope() {
        // The popup inserts `/<prefix>:<name>` using `scope_prefix`,
        // and the resolver routes via `matches_scope`. This test pins
        // the contract that the two stay in sync.
        let global = SkillSource::Global;
        // Globals use an empty prefix, so the popup inserts `/:<name>`.
        assert_eq!(global.scope_prefix(), "");
        assert!(global.matches_scope(""));
        // Hand-typed `/global:<name>` is not aliased to the global
        // source; it looks for a worktree literally named `global`.
        assert!(!global.matches_scope("global"));
        assert!(!global.matches_scope("zed"));

        let project = SkillSource::ProjectLocal {
            worktree_id: SkillScopeId(1),
            worktree_root_name: "zed".into(),
        };
        // Project-local skills are scoped by their worktree root name
        // so multiple open worktrees with same-named skills can each
        // be addressed unambiguously.
        assert_eq!(project.scope_prefix(), "zed");
        assert!(project.matches_scope("zed"));
        // The empty scope is reserved for globals.
        assert!(!project.matches_scope(""));
        // An unrelated worktree name (or MCP server name) must not
        // match a project skill from a different worktree.
        assert!(!project.matches_scope("extensions"));

        // A worktree literally named `global` is no longer ambiguous
        // with the global source: its skills are invoked as
        // `/global:<name>` while globals are invoked as `/:<name>`.
        let project_named_global = SkillSource::ProjectLocal {
            worktree_id: SkillScopeId(2),
            worktree_root_name: "global".into(),
        };
        assert_eq!(project_named_global.scope_prefix(), "global");
        assert!(project_named_global.matches_scope("global"));
        assert!(!project_named_global.matches_scope(""));
    }

    #[test]
    fn test_select_catalog_skills_emits_issue_for_dropped_skills() {
        // Each skill's name + description occupies ~10KB. With a 50KB
        // budget, only the first ~5 visible skills fit; the rest must
        // appear as loading issues so the UI can surface them.
        let description = "x".repeat(10 * 1024);
        let mut skills = Vec::new();
        let total = 10;
        for i in 0..total {
            let name = format!("skill-{i:02}");
            skills.push(Skill {
                name: name.clone(),
                description: description.clone(),
                source: SkillSource::Global,
                directory_path: PathBuf::from(format!("/skills/{name}")),
                skill_file_path: PathBuf::from(format!("/skills/{name}/SKILL.md")),
                load_warnings: Vec::new(),
                disable_model_invocation: false,
                embedded_body: None,
            });
        }

        let (kept, issues) = select_catalog_skills(&skills);

        assert!(
            kept.len() < skills.len(),
            "some skills should be dropped due to the budget (kept {} of {})",
            kept.len(),
            skills.len(),
        );
        assert_eq!(
            issues.len(),
            1,
            "all dropped skills should be consolidated into a single issue, got {issues:?}",
        );

        let kept_size: usize = kept
            .iter()
            .map(|s| s.name.len() + s.description.len())
            .sum();
        assert!(
            kept_size <= MAX_SKILL_DESCRIPTIONS_SIZE,
            "kept skills must fit in the budget (got {kept_size} bytes)",
        );

        let issue = &issues[0];
        assert_eq!(issue.kind, SkillLoadingIssueKind::CatalogBudgetExceeded);
        assert!(
            issue.message.contains("50KB") && issue.message.contains("budget"),
            "issue message {:?} should describe the budget",
            issue.message,
        );
        assert_eq!(
            issue.path,
            skills[kept.len()].skill_file_path,
            "issue path should match the first dropped skill",
        );

        for dropped_skill in &skills[kept.len()..total] {
            let name = &dropped_skill.name;
            assert!(
                issue.message.contains(name.as_str()),
                "issue message {:?} should mention the dropped skill name {name:?}",
                issue.message,
            );
            let bullet_line = format!("- {name}");
            assert!(
                issue
                    .message
                    .lines()
                    .any(|line| line.starts_with(&bullet_line)),
                "issue message {:?} should contain a bullet line starting with {bullet_line:?}",
                issue.message,
            );
        }
    }

    #[test]
    fn test_select_catalog_skills_stops_packing_after_first_overflow() {
        // Once a model-invocable skill overflows the budget, no later
        // skills should be admitted, even if they're small enough to fit
        // in the remaining sliver. This keeps the cutoff deterministic by
        // sort order rather than dependent on individual skill sizes.
        let half_description = "a".repeat(MAX_SKILL_DESCRIPTIONS_SIZE / 2);
        let big_description = "b".repeat(MAX_SKILL_DESCRIPTIONS_SIZE);
        let small_description = "c".repeat(100);

        let first = Skill {
            name: "skill-01-first".to_string(),
            description: half_description,
            source: SkillSource::Global,
            directory_path: PathBuf::from("/skills/skill-01-first"),
            skill_file_path: PathBuf::from("/skills/skill-01-first/SKILL.md"),
            load_warnings: Vec::new(),
            disable_model_invocation: false,
            embedded_body: None,
        };
        let second = Skill {
            name: "skill-02-overflows".to_string(),
            description: big_description,
            source: SkillSource::Global,
            directory_path: PathBuf::from("/skills/skill-02-overflows"),
            skill_file_path: PathBuf::from("/skills/skill-02-overflows/SKILL.md"),
            load_warnings: Vec::new(),
            disable_model_invocation: false,
            embedded_body: None,
        };
        let third = Skill {
            name: "skill-03-would-fit".to_string(),
            description: small_description,
            source: SkillSource::Global,
            directory_path: PathBuf::from("/skills/skill-03-would-fit"),
            skill_file_path: PathBuf::from("/skills/skill-03-would-fit/SKILL.md"),
            load_warnings: Vec::new(),
            disable_model_invocation: false,
            embedded_body: None,
        };

        // Sanity-check the test setup: the third skill is small enough
        // that a greedy packer would have squeezed it in alongside the
        // first one.
        let leftover_after_first =
            MAX_SKILL_DESCRIPTIONS_SIZE - (first.name.len() + first.description.len());
        assert!(
            third.name.len() + third.description.len() <= leftover_after_first,
            "third skill must fit in the leftover sliver for this test to be meaningful",
        );

        let skills = vec![first.clone(), second.clone(), third.clone()];
        let (kept, issues) = select_catalog_skills(&skills);

        let kept_names: Vec<&str> = kept.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(kept_names, vec![first.name.as_str()]);

        assert_eq!(issues.len(), 1, "expected a single consolidated issue");
        assert_eq!(issues[0].kind, SkillLoadingIssueKind::CatalogBudgetExceeded);
        assert_eq!(issues[0].path, second.skill_file_path);
        assert!(
            issues[0].message.contains(second.name.as_str()),
            "issue message {:?} should mention {:?}",
            issues[0].message,
            second.name,
        );
        assert!(
            issues[0].message.contains(third.name.as_str()),
            "issue message {:?} should mention {:?}",
            issues[0].message,
            third.name,
        );
        assert!(
            issues[0].message.contains("- "),
            "issue message {:?} should use bullet form when multiple skills are dropped",
            issues[0].message,
        );
    }

    #[test]
    fn test_select_catalog_skills_excludes_hidden_skills_from_catalog() {
        // Hidden skills (`disable_model_invocation: true`) are slash-only and
        // must not appear in the catalog returned by `select_catalog_skills`,
        // even when they would otherwise fit in the budget. They also don't
        // count against the budget, so a hidden skill larger than the entire
        // budget shouldn't generate a loading issue or prevent later visible
        // skills from fitting.
        let huge_description = "y".repeat(MAX_SKILL_DESCRIPTIONS_SIZE * 2);
        let hidden = Skill {
            name: "hidden-huge".to_string(),
            description: huge_description,
            source: SkillSource::Global,
            directory_path: PathBuf::from("/skills/hidden-huge"),
            skill_file_path: PathBuf::from("/skills/hidden-huge/SKILL.md"),
            load_warnings: Vec::new(),
            disable_model_invocation: true,
            embedded_body: None,
        };
        let visible = Skill {
            name: "visible".to_string(),
            description: "short".to_string(),
            source: SkillSource::Global,
            directory_path: PathBuf::from("/skills/visible"),
            skill_file_path: PathBuf::from("/skills/visible/SKILL.md"),
            load_warnings: Vec::new(),
            disable_model_invocation: false,
            embedded_body: None,
        };

        let (kept, issues) = select_catalog_skills(&[hidden, visible]);

        assert!(issues.is_empty(), "expected no issues, got: {issues:?}");
        let kept_names: Vec<&str> = kept.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(kept_names, vec!["visible"]);
    }

    #[gpui::test]
    async fn test_maintaining_project_context(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/",
            json!({
                "a": {}
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        // Creating a session registers the project and triggers context building.
        let connection = NativeAgentConnection(agent.clone());
        let _acp_thread = cx
            .update(|cx| {
                Rc::new(connection).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let thread = agent.read_with(cx, |agent, _cx| {
            agent.sessions.values().next().unwrap().thread.clone()
        });

        agent.read_with(cx, |agent, cx| {
            let project_id = project.entity_id();
            let state = agent.projects.get(&project_id).unwrap();
            assert_eq!(state.project_context.read(cx).worktrees, vec![]);
            assert_eq!(thread.read(cx).project_context().read(cx).worktrees, vec![]);
        });

        let worktree = project
            .update(cx, |project, cx| project.create_worktree("/a", true, cx))
            .await
            .unwrap();
        cx.run_until_parked();
        agent.read_with(cx, |agent, cx| {
            let project_id = project.entity_id();
            let state = agent.projects.get(&project_id).unwrap();
            let expected_worktrees = vec![WorktreeContext {
                root_name: "a".into(),
                abs_path: Path::new("/a").into(),
                rules_file: None,
            }];
            assert_eq!(state.project_context.read(cx).worktrees, expected_worktrees);
            assert_eq!(
                thread.read(cx).project_context().read(cx).worktrees,
                expected_worktrees
            );
        });

        // Creating `/a/.rules` updates the project context.
        fs.insert_file("/a/.rules", Vec::new()).await;
        cx.run_until_parked();
        agent.read_with(cx, |agent, cx| {
            let project_id = project.entity_id();
            let state = agent.projects.get(&project_id).unwrap();
            let rules_entry = worktree
                .read(cx)
                .entry_for_path(rel_path(".rules"))
                .unwrap();
            let expected_worktrees = vec![WorktreeContext {
                root_name: "a".into(),
                abs_path: Path::new("/a").into(),
                rules_file: Some(RulesFileContext {
                    path_in_worktree: rel_path(".rules").into(),
                    text: "".into(),
                    project_entry_id: rules_entry.id.to_usize(),
                }),
            }];
            assert_eq!(state.project_context.read(cx).worktrees, expected_worktrees);
            assert_eq!(
                thread.read(cx).project_context().read(cx).worktrees,
                expected_worktrees
            );
        });
    }

    #[gpui::test]
    async fn test_global_skills_load_and_reload(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let skills_dir = global_skills_dir();
        let initial_skill_dir = skills_dir.join("my-skill");
        let initial_skill_path = initial_skill_dir.join("SKILL.md");
        fs.create_dir(&initial_skill_dir).await.unwrap();
        fs.insert_file(
            &initial_skill_path,
            b"---\nname: my-skill\ndescription: First version\n---\n\nbody-v1".to_vec(),
        )
        .await;

        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        // Simulate the user-interaction trigger that the agent panel
        // fires (input focus, slash autocomplete, or submit). In tests
        // we call it directly because there's no panel.
        cx.update(|cx| {
            agent.update(cx, |agent, cx| agent.ensure_skills_scan_started(cx));
        });

        let connection = NativeAgentConnection(agent.clone());
        let _acp_thread = cx
            .update(|cx| {
                Rc::new(connection).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        // The pre-existing skill should be loaded into the project state.
        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project.entity_id()).unwrap();
            let user = user_skills(&state.skills);
            assert_eq!(user.len(), 1);
            assert_eq!(user[0].name, "my-skill");
            assert_eq!(user[0].description, "First version");
        });

        // Modify the SKILL.md and verify the project context refreshes.
        fs.write(
            &initial_skill_path,
            b"---\nname: my-skill\ndescription: Second version\n---\n\nbody-v2",
        )
        .await
        .unwrap();
        cx.run_until_parked();

        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project.entity_id()).unwrap();
            let user = user_skills(&state.skills);
            assert_eq!(user.len(), 1);
            assert_eq!(user[0].description, "Second version");
        });
    }

    #[gpui::test]
    async fn test_global_skill_with_long_description_loads_with_warning(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let skills_dir = global_skills_dir();
        let skill_dir = skills_dir.join("long-description");
        let skill_path = skill_dir.join("SKILL.md");
        let long_description = "a".repeat(agent_skills::MAX_SKILL_DESCRIPTION_LEN + 1);
        fs.create_dir(&skill_dir).await.unwrap();
        fs.insert_file(
            &skill_path,
            format!("---\nname: long-description\ndescription: {long_description}\n---\n\nbody")
                .into_bytes(),
        )
        .await;

        let project = Project::test(fs.clone(), [], cx).await;
        let project_id = project.entity_id();
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        cx.update(|cx| {
            agent.update(cx, |agent, cx| agent.ensure_skills_scan_started(cx));
        });

        let connection = NativeAgentConnection(agent.clone());
        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection.clone()).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let loaded_skill = agent.read_with(cx, |agent, cx| {
            let state = agent.projects.get(&project_id).unwrap();
            let user = user_skills(&state.skills);
            assert_eq!(user.len(), 1);
            assert_eq!(user[0].name, "long-description");
            assert_eq!(user[0].description, long_description);

            let catalog_names: Vec<&str> = state
                .project_context
                .read(cx)
                .skills()
                .iter()
                .map(|skill| skill.name.as_str())
                .collect();
            assert!(
                catalog_names.contains(&"long-description"),
                "long-description skill should remain in the model catalog: {catalog_names:?}"
            );

            assert!(
                state.skill_loading_issues.iter().any(|issue| {
                    issue.kind == SkillLoadingIssueKind::DescriptionTooLong
                        && issue.path == skill_path
                        && issue.message.to_string().contains("1024-character limit")
                }),
                "expected a description-length warning issue, got {:?}",
                state.skill_loading_issues
            );

            (*user[0]).clone()
        });

        let session_id = acp_thread.read_with(cx, |thread, _cx| thread.session_id().clone());
        cx.update(|cx| {
            let available_skills = connection.available_skills(&session_id, cx);
            let available_skill = available_skills
                .iter()
                .find(|skill| skill.name == "long-description")
                .expect("long-description should appear in available skills");
            assert_eq!(available_skill.description, long_description);
            assert!(
                available_skill
                    .warning
                    .as_ref()
                    .is_some_and(|warning| warning.contains("1024-character limit")),
                "available skill should expose warning text, got {:?}",
                available_skill.warning
            );
        });

        let body = agent_skills::read_skill_body(fs.as_ref(), &loaded_skill.skill_file_path)
            .await
            .expect("body should load despite description-length warning");
        assert_eq!(body, "body");
    }

    #[gpui::test]
    async fn test_symlinked_global_skills_load_and_reload(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let skills_dir = global_skills_dir();
        let external_skill_dir = PathBuf::from(path!("/external/my-skill"));
        let skill_link_dir = skills_dir.join("my-skill");
        let skill_link_path = skill_link_dir.join("SKILL.md");

        fs.insert_tree(
            &external_skill_dir,
            json!({
                "SKILL.md": "---\nname: my-skill\ndescription: First symlinked version\n---\n\nbody-v1"
            }),
        )
        .await;
        fs.create_dir(&skills_dir).await.unwrap();
        fs.create_symlink(&skill_link_dir, external_skill_dir)
            .await
            .unwrap();

        let project = Project::test(fs.clone(), [], cx).await;
        let project_id = project.entity_id();
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        cx.update(|cx| {
            agent.update(cx, |agent, cx| agent.ensure_skills_scan_started(cx));
        });

        let connection = NativeAgentConnection(agent.clone());
        let _acp_thread = cx
            .update(|cx| {
                Rc::new(connection).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let loaded_skill = agent.read_with(cx, |agent, cx| {
            let state = agent.projects.get(&project_id).unwrap();
            let user = user_skills(&state.skills);
            assert_eq!(user.len(), 1);
            assert_eq!(user[0].name, "my-skill");
            assert_eq!(user[0].description, "First symlinked version");
            assert_eq!(user[0].source, SkillSource::Global);
            assert_eq!(user[0].skill_file_path, skill_link_path);

            let catalog_skills = state.project_context.read(cx).skills();
            let catalog_skill = catalog_skills
                .iter()
                .find(|skill| skill.name == "my-skill")
                .expect("symlinked skill should be included in the model-facing catalog");
            assert_eq!(catalog_skill.description, "First symlinked version");
            assert_eq!(
                catalog_skill.location,
                skill_link_path.to_string_lossy().as_ref()
            );

            (*user[0]).clone()
        });
        let body = agent_skills::read_skill_body(fs.as_ref(), &loaded_skill.skill_file_path)
            .await
            .unwrap();
        assert_eq!(body, "body-v1");

        fs.write(
            &skill_link_path,
            b"---\nname: my-skill\ndescription: Second symlinked version\n---\n\nbody-v2",
        )
        .await
        .unwrap();
        cx.run_until_parked();

        let reloaded_skill = agent.read_with(cx, |agent, cx| {
            let state = agent.projects.get(&project_id).unwrap();
            let user = user_skills(&state.skills);
            assert_eq!(user.len(), 1);
            assert_eq!(user[0].name, "my-skill");
            assert_eq!(user[0].description, "Second symlinked version");
            assert_eq!(user[0].source, SkillSource::Global);
            assert_eq!(user[0].skill_file_path, skill_link_path);

            let catalog_skills = state.project_context.read(cx).skills();
            let catalog_skill = catalog_skills
                .iter()
                .find(|skill| skill.name == "my-skill")
                .expect("reloaded symlinked skill should be included in the model-facing catalog");
            assert_eq!(catalog_skill.description, "Second symlinked version");
            assert_eq!(
                catalog_skill.location,
                skill_link_path.to_string_lossy().as_ref()
            );

            (*user[0]).clone()
        });
        let body = agent_skills::read_skill_body(fs.as_ref(), &reloaded_skill.skill_file_path)
            .await
            .unwrap();
        assert_eq!(body, "body-v2");
    }

    #[gpui::test]
    async fn test_global_skills_dir_created_after_startup(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let skills_dir = global_skills_dir();

        // Intentionally do NOT pre-create `skills_dir`. The first scan
        // trigger should find no directory and leave the watch state
        // idle; a later trigger after the directory is created should
        // attach to the deepest existing ancestor and react when the
        // directory is created later.

        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        // First scan trigger: nothing on disk yet, state stays idle.
        cx.update(|cx| {
            agent.update(cx, |agent, cx| agent.ensure_skills_scan_started(cx));
        });

        let connection = NativeAgentConnection(agent.clone());
        let _acp_thread = cx
            .update(|cx| {
                Rc::new(connection).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        // No skills directory exists yet, so no skills should be loaded.
        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project.entity_id()).unwrap();
            assert!(
                user_skills(&state.skills).is_empty(),
                "expected no user skills before the global skills dir exists, got {:?}",
                state.skills
            );
        });

        // Create the global skills directory and a skill within it.
        let new_skill_dir = skills_dir.join("late-skill");
        fs.create_dir(&new_skill_dir).await.unwrap();
        fs.insert_file(
            &new_skill_dir.join("SKILL.md"),
            b"---\nname: late-skill\ndescription: Created after startup\n---\n\nbody".to_vec(),
        )
        .await;

        // Fire the trigger again, simulating the user interacting with
        // the agent panel after creating the skills directory. The
        // second scan should find the directory and start the watch,
        // which refreshes project context.
        cx.update(|cx| {
            agent.update(cx, |agent, cx| agent.ensure_skills_scan_started(cx));
        });
        cx.run_until_parked();

        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project.entity_id()).unwrap();
            let user = user_skills(&state.skills);
            assert_eq!(user.len(), 1);
            assert_eq!(user[0].name, "late-skill");
            assert_eq!(user[0].description, "Created after startup");
        });
    }

    /// Regression test for the case where a skill is added (e.g. by the
    /// SKILL.md file watcher) AFTER a session is registered. The system
    /// prompt and slash-command list both read live state, so they pick
    /// up the new skill automatically. The `SkillTool` registered on the
    /// thread used to hold a stale snapshot of `state.skills` taken at
    /// thread-construction time, which meant the model would see the new
    /// skill in `<available_skills>` but get "not found" when it tried to
    /// invoke it. The fix wires the tool to a dynamic resolver closure
    /// that re-reads `state.skills` for the project on every invocation.
    #[gpui::test]
    async fn test_skills_added_after_session_visible_to_skill_tool(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let skills_dir = global_skills_dir();

        // No skills directory exists at startup; the watcher should
        // create one and pick up SKILL.md when it's added later.
        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        // First scan trigger: nothing on disk yet.
        cx.update(|cx| {
            agent.update(cx, |agent, cx| agent.ensure_skills_scan_started(cx));
        });

        let connection = NativeAgentConnection(agent.clone());
        let _acp_thread = cx
            .update(|cx| {
                Rc::new(connection).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let project_id = project.entity_id();
        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project_id).unwrap();
            assert!(
                user_skills(&state.skills).is_empty(),
                "expected no user skills before the global skills dir exists, got {:?}",
                state.skills
            );
        });

        // Build the same resolver closure that `register_session` uses.
        // This is the production resolver factored into a helper so the
        // test can verify resolution behavior directly without setting
        // up the full tool-call plumbing (`ToolInput`,
        // `ToolCallEventStream`, authorization channel, ...).
        let resolve =
            cx.update(|_cx| super::skills_resolver_for_project(agent.downgrade(), project_id));

        // Sanity check: before any skills exist, the resolver returns an
        // empty list — NOT the snapshot that `Thread::new` would have
        // captured.
        cx.update(|cx| {
            let all = resolve(cx);
            let user: Vec<_> = all
                .iter()
                .filter(|s| !matches!(s.source, SkillSource::BuiltIn))
                .collect();
            assert!(user.is_empty());
        });

        // Now create a SKILL.md AFTER the session was registered. With
        // the old code this would be invisible to the `SkillTool`
        // because the tool held an `Arc<Vec<Skill>>` snapshot taken at
        // thread construction time.
        let new_skill_dir = skills_dir.join("my-skill");
        fs.create_dir(&new_skill_dir).await.unwrap();
        fs.insert_file(
            &new_skill_dir.join("SKILL.md"),
            b"---\nname: my-skill\ndescription: Created after session\n---\n\nbody".to_vec(),
        )
        .await;

        // Second scan trigger: now the directory exists, so the scan
        // starts the watch and refreshes project context.
        cx.update(|cx| {
            agent.update(cx, |agent, cx| agent.ensure_skills_scan_started(cx));
        });
        cx.run_until_parked();

        // `state.skills` reflects the new skill (the watcher ran).
        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project_id).unwrap();
            let user = user_skills(&state.skills);
            assert_eq!(user.len(), 1);
            assert_eq!(user[0].name, "my-skill");
        });

        // The resolver the `SkillTool` uses must see it too. This is the
        // crux of the regression test: the tool's view of skills is
        // resolved at invocation time, not at thread-construction time.
        cx.update(|cx| {
            let all = resolve(cx);
            let snapshot: Vec<_> = all
                .iter()
                .filter(|s| !matches!(s.source, SkillSource::BuiltIn))
                .collect();
            assert_eq!(
                snapshot.len(),
                1,
                "dynamic resolver should see the new skill"
            );
            assert_eq!(snapshot[0].name, "my-skill");
            assert_eq!(snapshot[0].description, "Created after session");
        });

        // And rendering the envelope through the same path the tool uses
        // produces a `<skill_content name="my-skill">` block, confirming
        // the model would see the new skill if it invoked the tool.
        let skill_for_render = cx.update(|cx| {
            let snapshot = resolve(cx);
            snapshot
                .iter()
                .find(|s| s.name == "my-skill" && !s.disable_model_invocation)
                .cloned()
                .expect("my-skill should be model-invocable")
        });
        let body = agent_skills::read_skill_body(fs.as_ref(), &skill_for_render.skill_file_path)
            .await
            .expect("skill body should load");
        let rendered = render_skill_envelope(&skill_for_render, &body);
        assert!(
            rendered.contains("<skill_content name=\"my-skill\">"),
            "rendered envelope missing skill_content tag: {rendered}"
        );
    }

    /// Subagents must inherit access to the same skills as their parent.
    /// Production wires this up in `NativeThreadEnvironment::create_subagent_thread`,
    /// which calls `agent.register_session(subagent, project_id, ...)` —
    /// `register_session` is what installs the `SkillTool` on the thread
    /// using a resolver closure keyed on `project_id`. Because the
    /// subagent shares its parent's `project_id`, both threads end up
    /// resolving skills against the same `state.skills`.
    ///
    /// This test exercises that production path directly: it creates a
    /// parent session via the agent connection, builds a subagent thread
    /// the same way `create_subagent_thread` does, and runs it through
    /// `register_session`. It then asserts that the `SkillTool` is
    /// registered on the subagent thread and that resolving against the
    /// same `project_id` produces the same skill set the parent sees.
    #[gpui::test]
    async fn test_subagent_skills_lookup_matches_parent(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let skills_dir = global_skills_dir();
        let skill_dir = skills_dir.join("shared-skill");
        fs.create_dir(&skill_dir).await.unwrap();
        fs.insert_file(
            &skill_dir.join("SKILL.md"),
            b"---\nname: shared-skill\ndescription: A shared skill\n---\n\nbody".to_vec(),
        )
        .await;

        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        // Open a parent session through the connection, the same way
        // production does. This triggers project-context refresh which
        // populates `state.skills` for the project.
        let connection = NativeAgentConnection(agent.clone());
        let _parent_acp = cx
            .update(|cx| {
                Rc::new(connection).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let project_id = project.entity_id();

        // Sanity check: resolving against the parent's project sees the skill.
        let parent_resolve =
            cx.update(|_cx| super::skills_resolver_for_project(agent.downgrade(), project_id));
        cx.update(|cx| {
            let all = parent_resolve(cx);
            let parent_skills: Vec<_> = all
                .iter()
                .filter(|s| !matches!(s.source, SkillSource::BuiltIn))
                .collect();
            assert_eq!(parent_skills.len(), 1);
            assert_eq!(parent_skills[0].name, "shared-skill");
        });

        // Grab the parent thread out of the agent's session map. This
        // mirrors what `create_subagent_thread` does internally — it
        // looks up the parent session by `parent_session_id` and reads
        // its `project_id` to forward to `register_session`.
        let (parent_thread, parent_project_id) = agent.read_with(cx, |agent, _cx| {
            let session = agent
                .sessions
                .values()
                .next()
                .expect("parent session should exist");
            (session.thread.clone(), session.project_id)
        });
        assert_eq!(parent_project_id, project_id);

        // Build the subagent thread the same way
        // `NativeThreadEnvironment::create_subagent_thread` does.
        let subagent_thread =
            cx.update(|cx| cx.new(|cx| Thread::new_subagent(&parent_thread, None, cx)));

        // Run the subagent through the production registration path.
        // This is what installs the `SkillTool` on the thread.
        let _subagent_acp = agent.update(cx, |agent, cx| {
            agent.register_session(subagent_thread.clone(), parent_project_id, cx)
        });

        // Verify the subagent thread has the `SkillTool` installed —
        // without `register_session`, it would not.
        subagent_thread.read_with(cx, |thread, _cx| {
            assert!(thread.is_subagent());
            assert!(
                thread.has_registered_tool(SkillTool::NAME),
                "subagent should have SkillTool registered after register_session"
            );
        });

        // The subagent's `SkillTool` is wired to a resolver closure keyed
        // on the same `project_id` the parent used, so it sees the same
        // skill set. We check this by constructing an equivalent resolver
        // against the same project_id and asserting it matches.
        let subagent_resolve = cx
            .update(|_cx| super::skills_resolver_for_project(agent.downgrade(), parent_project_id));
        cx.update(|cx| {
            let all = subagent_resolve(cx);
            let subagent_skills: Vec<_> = all
                .iter()
                .filter(|s| !matches!(s.source, SkillSource::BuiltIn))
                .collect();
            assert_eq!(subagent_skills.len(), 1);
            assert_eq!(subagent_skills[0].name, "shared-skill");
        });
    }

    #[gpui::test]
    async fn test_skills_appear_as_available_skills(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let skills_dir = global_skills_dir();

        // Two skills: one model-invocable (default), one slash-only via
        // `disable-model-invocation: true`. Both should still appear in
        // the slash menu as first-class skills.
        let visible_dir = skills_dir.join("visible-skill");
        fs.create_dir(&visible_dir).await.unwrap();
        fs.insert_file(
            &visible_dir.join("SKILL.md"),
            b"---\nname: visible-skill\ndescription: Visible skill\n---\n\nbody".to_vec(),
        )
        .await;

        let hidden_dir = skills_dir.join("deploy");
        fs.create_dir(&hidden_dir).await.unwrap();
        fs.insert_file(
            &hidden_dir.join("SKILL.md"),
            b"---\nname: deploy\ndescription: Deploy to prod\ndisable-model-invocation: true\n---\n\nbody"
                .to_vec(),
        )
        .await;

        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        let connection = NativeAgentConnection(agent.clone());
        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection.clone()).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let project_id = project.entity_id();
        let session_id = acp_thread.read_with(cx, |thread, _cx| thread.session_id().clone());

        acp_thread.read_with(cx, |thread, _cx| {
            let commands = thread.available_commands();
            let names: Vec<&str> = commands.iter().map(|c| c.name()).collect();
            assert!(
                !names.contains(&"visible-skill"),
                "skills should not be exposed as ACP slash commands: {names:?}"
            );
            assert!(
                !names.contains(&"deploy"),
                "slash-only skills should not be exposed as ACP slash commands: {names:?}"
            );
        });

        cx.update(|cx| {
            let skills = connection.available_skills(&session_id, cx);
            let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
            assert!(
                names.contains(&"visible-skill"),
                "visible skill missing from available skills: {names:?}"
            );
            assert!(
                names.contains(&"deploy"),
                "slash-only skill missing from available skills: {names:?}"
            );
        });

        // The model's catalog (ProjectContext.skills) should NOT include
        // `deploy` since it has disable_model_invocation set.
        agent.read_with(cx, |agent, cx| {
            let state = agent.projects.get(&project_id).unwrap();
            let catalog: Vec<&str> = state
                .project_context
                .read(cx)
                .skills()
                .iter()
                .map(|s| s.name.as_str())
                .collect();
            assert!(
                catalog.contains(&"visible-skill"),
                "visible skill missing from catalog: {catalog:?}"
            );
            assert!(
                !catalog.contains(&"deploy"),
                "deploy should be excluded from catalog: {catalog:?}"
            );
        });
    }

    async fn agent_with_project_session(
        fs: Arc<FakeFs>,
        project: &Entity<Project>,
        cx: &mut TestAppContext,
    ) -> (Entity<NativeAgent>, Entity<acp_thread::AcpThread>) {
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs, cx));
        let connection = NativeAgentConnection(agent.clone());
        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        (agent, acp_thread)
    }

    fn context_worktree_paths(
        agent: &Entity<NativeAgent>,
        project: &Entity<Project>,
        cx: &mut TestAppContext,
    ) -> Vec<Arc<Path>> {
        agent.read_with(cx, |agent, cx| {
            agent.projects[&project.entity_id()]
                .project_context
                .read(cx)
                .worktrees
                .iter()
                .map(|worktree| worktree.abs_path.clone())
                .collect()
        })
    }

    #[gpui::test]
    async fn test_project_context_keeps_worktree_readded_during_rebuild(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/a", json!({})).await;
        // Enough skills that the rebuild from the removal is still loading
        // them when the re-added worktree arrives.
        for index in 0..20 {
            let name = format!("skill-{index}");
            fs.insert_tree(
                agent_skills::global_skills_dir().join(&name),
                json!({ "SKILL.md": format!("---\nname: {name}\ndescription: test\n---\n") }),
            )
            .await;
        }
        let project = Project::test(fs.clone(), [Path::new("/a")], cx).await;
        let (agent, _acp_thread) = agent_with_project_session(fs, &project, cx).await;
        assert_eq!(
            context_worktree_paths(&agent, &project, cx),
            [Arc::from(Path::new("/a"))]
        );

        let worktree_id = project.read_with(cx, |project, cx| {
            project.visible_worktrees(cx).next().unwrap().read(cx).id()
        });
        project.update(cx, |project, cx| project.remove_worktree(worktree_id, cx));
        project
            .update(cx, |project, cx| project.create_worktree("/a", true, cx))
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            context_worktree_paths(&agent, &project, cx),
            [Arc::from(Path::new("/a"))]
        );
    }

    #[gpui::test]
    async fn test_invisible_worktrees_dont_rebuild_project_context(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/a", json!({})).await;
        fs.insert_tree("/outside", json!({ "file.txt": "text" }))
            .await;
        // Each rebuild lists the global skills dir.
        fs.insert_tree(agent_skills::global_skills_dir(), json!({}))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/a")], cx).await;
        let (_agent, _acp_thread) = agent_with_project_session(fs.clone(), &project, cx).await;
        let worktree_count = |cx: &mut TestAppContext| {
            project.read_with(cx, |project, cx| project.worktrees(cx).count())
        };
        let read_dir_count = fs.read_dir_call_count();

        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer("/outside/file.txt", cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(worktree_count(cx), 2);
        drop(buffer);
        // Dropped entities are only freed when effects are next flushed.
        cx.update(|_| {});
        cx.run_until_parked();
        assert_eq!(worktree_count(cx), 1);

        assert_eq!(fs.read_dir_call_count(), read_dir_count);
    }

    #[gpui::test]
    async fn test_project_skills_require_worktree_trust(cx: &mut TestAppContext) {
        use collections::{HashMap, HashSet};
        use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};

        init_test(cx);
        cx.update(|cx| {
            // The trust global isn't created by `init_test`. We need it
            // for `Project::test_with_worktree_trust` to actually wire up
            // trust tracking and for our subscription in
            // `register_project_with_initial_context` to fire.
            trusted_worktrees::init(HashMap::default(), cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".agents": {
                    "skills": {
                        "my-skill": {
                            "SKILL.md": "---\nname: my-skill\ndescription: A project skill\n---\n\nbody"
                        }
                    }
                }
            }),
        )
        .await;

        // `test_with_worktree_trust` initializes the trust system and
        // starts every worktree as restricted, mirroring production
        // behavior on a freshly opened folder.
        let project =
            Project::test_with_worktree_trust(fs.clone(), [Path::new("/project")], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        let connection = NativeAgentConnection(agent.clone());
        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection.clone()).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/project")]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let project_id = project.entity_id();
        let session_id = acp_thread.read_with(cx, |thread, _cx| thread.session_id().clone());
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        // Untrusted: project skills are excluded from the loaded list and
        // never make it into the catalog or slash commands.
        agent.read_with(cx, |agent, cx| {
            let state = agent.projects.get(&project_id).unwrap();
            assert!(
                user_skills(&state.skills).is_empty(),
                "untrusted worktree skills should not load: {:?}",
                state
                    .skills
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
            );
            let commands = acp_thread.read(cx).available_commands();
            let names: Vec<&str> = commands.iter().map(|c| c.name()).collect();
            assert!(
                !names.contains(&"my-skill"),
                "untrusted skill leaked into slash commands: {names:?}"
            );
        });

        // Granting trust should trigger a context refresh; the skill then
        // appears in both the catalog and the slash-command list.
        cx.update(|cx| {
            let trusted_worktrees = TrustedWorktrees::try_get_global(cx)
                .expect("trusted worktrees global initialized by test_with_worktree_trust");
            trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                trusted_worktrees.trust(
                    &project.read(cx).worktree_store(),
                    HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project_id).unwrap();
            let user = user_skills(&state.skills);
            let names: Vec<&str> = user.iter().map(|s| s.name.as_str()).collect();
            assert_eq!(names, vec!["my-skill"]);
        });

        cx.update(|cx| {
            let skills = connection.available_skills(&session_id, cx);
            let skill_names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
            assert!(
                skill_names.contains(&"my-skill"),
                "trusted skill should appear in available skills: {skill_names:?}"
            );
        });
    }

    /// Open a session against a freshly created project and trust its only
    /// worktree, so project-local skills load. Returns the agent, the
    /// project, and the worktree id of the project root.
    async fn open_trusted_project_skills(
        cx: &mut TestAppContext,
        fs: Arc<FakeFs>,
        root: &str,
    ) -> (
        Entity<NativeAgent>,
        Entity<Project>,
        WorktreeId,
        Entity<AcpThread>,
    ) {
        use collections::{HashMap, HashSet};
        use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};

        cx.update(|cx| {
            trusted_worktrees::init(HashMap::default(), cx);
        });

        let project = Project::test_with_worktree_trust(fs.clone(), [Path::new(root)], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));

        let connection = NativeAgentConnection(agent.clone());
        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection).new_session(
                    project.clone(),
                    PathList::new(&[Path::new(root)]),
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        cx.update(|cx| {
            let trusted_worktrees = TrustedWorktrees::try_get_global(cx)
                .expect("trusted worktrees global initialized by test_with_worktree_trust");
            trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                trusted_worktrees.trust(
                    &project.read(cx).worktree_store(),
                    HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                    cx,
                );
            });
        });
        cx.run_until_parked();

        (agent, project, worktree_id, acp_thread)
    }

    /// The body resolver for a project-local skill must read the file
    /// through a project buffer rather than the local filesystem. This is
    /// what makes project skills resolvable in remote workspaces, where
    /// the `fs` the agent holds is the client's filesystem and not where
    /// the project files actually live. We prove the buffer path is used
    /// by editing the buffer in memory (without saving) and asserting the
    /// resolver returns the edited body, not the on-disk body.
    #[gpui::test]
    async fn test_project_skill_body_resolves_through_buffer(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".agents": {
                    "skills": {
                        "my-skill": {
                            "SKILL.md": "---\nname: my-skill\ndescription: A project skill\n---\n\ndisk body"
                        }
                    }
                }
            }),
        )
        .await;

        let (agent, project, worktree_id, _acp_thread) =
            open_trusted_project_skills(cx, fs.clone(), "/project").await;
        let project_id = project.entity_id();

        let skill = agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project_id).unwrap();
            user_skills(&state.skills)
                .into_iter()
                .find(|s| s.name == "my-skill")
                .cloned()
                .expect("project skill should be loaded")
        });
        assert!(matches!(skill.source, SkillSource::ProjectLocal { .. }));

        let resolver =
            cx.update(|_cx| super::skill_body_resolver_for_project(project.clone(), fs.clone()));

        let body = cx
            .update(|cx| resolver(skill.clone(), &mut cx.to_async()))
            .await
            .unwrap();
        assert_eq!(body, "disk body");

        // Edit the buffer in memory without writing to disk.
        let relative_path: Arc<RelPath> = rel_path(".agents/skills/my-skill/SKILL.md").into();
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, relative_path), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.set_text(
                "---\nname: my-skill\ndescription: A project skill\n---\n\nedited body",
                cx,
            );
        });

        let body = cx
            .update(|cx| resolver(skill.clone(), &mut cx.to_async()))
            .await
            .unwrap();
        assert_eq!(
            body, "edited body",
            "resolver must read the in-memory buffer, not the on-disk file"
        );
        cx.update(|cx| {
            use project::trusted_worktrees::PathTrust;
            TrustedWorktrees::try_get_global(cx)
                .expect("trust initialized")
                .update(cx, |trusted_worktrees, cx| {
                    trusted_worktrees.restrict(
                        project.read(cx).worktree_store().downgrade(),
                        collections::HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                        cx,
                    );
                });
        });
        let error = cx
            .update(|cx| resolver(skill, &mut cx.to_async()))
            .await
            .expect_err("a retained skill cannot bypass revoked worktree trust");
        assert!(error.to_string().contains("restricted"));
    }

    /// A project SKILL.md whose on-disk size exceeds the cap must be
    /// rejected with a size-limit error and excluded from the loaded
    /// skills, exercising the size guard in `load_project_skills`.
    #[gpui::test]
    async fn test_oversized_project_skill_reports_error(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let oversized = format!(
            "---\nname: huge-skill\ndescription: Too big\n---\n\n{}",
            "a".repeat(MAX_SKILL_FILE_SIZE + 1)
        );
        fs.insert_tree(
            "/project",
            json!({
                ".agents": { "skills": { "huge-skill": { "SKILL.md": oversized } } }
            }),
        )
        .await;

        let (agent, project, _worktree_id, _acp_thread) =
            open_trusted_project_skills(cx, fs.clone(), "/project").await;
        let project_id = project.entity_id();

        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project_id).unwrap();
            assert!(
                user_skills(&state.skills).is_empty(),
                "oversized skill must not load: {:?}",
                user_skills(&state.skills)
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
            );
            assert!(
                state
                    .skill_loading_issues
                    .iter()
                    .any(|issue| issue.kind == SkillLoadingIssueKind::LoadFailed
                        && issue.message.to_string().contains("maximum size")),
                "expected a size-limit error, got {:?}",
                state.skill_loading_issues
            );
        });
    }

    /// A malformed project SKILL.md must surface a per-skill load error
    /// without preventing sibling skills in the same worktree from
    /// loading.
    #[gpui::test]
    async fn test_malformed_project_skill_reports_error(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".agents": {
                    "skills": {
                        "good": {
                            "SKILL.md": "---\nname: good\ndescription: Fine\n---\n\nbody"
                        },
                        "bad": {
                            "SKILL.md": "this file has no frontmatter"
                        }
                    }
                }
            }),
        )
        .await;

        let (agent, project, _worktree_id, _acp_thread) =
            open_trusted_project_skills(cx, fs.clone(), "/project").await;
        let project_id = project.entity_id();

        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project_id).unwrap();
            let names: Vec<&str> = user_skills(&state.skills)
                .iter()
                .map(|s| s.name.as_str())
                .collect();
            assert_eq!(names, vec!["good"], "only the valid skill should load");
            assert!(
                state
                    .skill_loading_issues
                    .iter()
                    .any(|issue| issue.kind == SkillLoadingIssueKind::LoadFailed
                        && issue.path.ends_with("bad/SKILL.md")),
                "expected an error for the malformed skill, got {:?}",
                state.skill_loading_issues
            );
        });
    }

    /// The skill catalog (metadata) is also loaded through project
    /// buffers, and the broadened `.agents` refresh trigger must rebuild
    /// it when files under `.agents` change. We edit the SKILL.md buffer
    /// in memory, then touch an unrelated file directly under `.agents`
    /// (not under `.agents/skills`) and assert the catalog reflects the
    /// in-memory edit. Under the previous `.agents/skills`-only trigger
    /// this refresh would not have fired.
    #[gpui::test]
    async fn test_project_skill_metadata_refreshes_from_buffer(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".agents": {
                    "skills": {
                        "my-skill": {
                            "SKILL.md": "---\nname: my-skill\ndescription: Original\n---\n\nbody"
                        }
                    }
                }
            }),
        )
        .await;

        let (agent, project, worktree_id, _acp_thread) =
            open_trusted_project_skills(cx, fs.clone(), "/project").await;
        let project_id = project.entity_id();

        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project_id).unwrap();
            let skill = user_skills(&state.skills)
                .into_iter()
                .find(|s| s.name == "my-skill")
                .expect("skill should be loaded");
            assert_eq!(skill.description, "Original");
        });

        let relative_path: Arc<RelPath> = rel_path(".agents/skills/my-skill/SKILL.md").into();
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, relative_path), cx)
            })
            .await
            .unwrap();
        buffer.update(cx, |buffer, cx| {
            buffer.set_text(
                "---\nname: my-skill\ndescription: Edited in buffer\n---\n\nbody",
                cx,
            );
        });

        // Touch a file directly under `.agents` (not under
        // `.agents/skills`) to trigger the broadened refresh path.
        fs.insert_file("/project/.agents/marker.txt", b"hello".to_vec())
            .await;
        cx.run_until_parked();

        agent.read_with(cx, |agent, _cx| {
            let state = agent.projects.get(&project_id).unwrap();
            let skill = user_skills(&state.skills)
                .into_iter()
                .find(|s| s.name == "my-skill")
                .expect("skill should still be loaded");
            assert_eq!(
                skill.description, "Edited in buffer",
                "catalog must reflect the in-memory buffer after a refresh"
            );
        });
    }

    #[gpui::test]
    async fn test_listing_models(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({ "a": {}  })).await;
        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let connection = NativeAgentConnection(
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx)),
        );

        // Create a thread/session
        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection.clone()).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();

        let session_id = cx.update(|cx| acp_thread.read(cx).session_id().clone());

        let models = cx
            .update(|cx| {
                connection
                    .model_selector(&session_id)
                    .unwrap()
                    .list_models(cx)
            })
            .await
            .unwrap();

        let acp_thread::AgentModelList::Grouped(models) = models else {
            panic!("Unexpected model group");
        };
        assert_eq!(
            models,
            IndexMap::from_iter([(
                AgentModelGroupName("Fake".into()),
                vec![AgentModelInfo {
                    id: AgentModelId::new("fake/fake"),
                    name: "Fake".into(),
                    description: None,
                    icon: Some(acp_thread::AgentModelIcon::Named(
                        ui::IconName::ZedAssistant
                    )),
                    is_latest: false,
                    disabled: None,
                    cost: None,
                }]
            )])
        );
    }

    #[gpui::test]
    async fn test_model_selection_persists_to_settings(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(paths::settings_file().parent().unwrap())
            .await
            .unwrap();
        fs.insert_file(
            paths::settings_file(),
            json!({
                "agent": {
                    "default_model": {
                        "provider": "foo",
                        "model": "bar"
                    }
                }
            })
            .to_string()
            .into_bytes(),
        )
        .await;
        let project = Project::test(fs.clone(), [], cx).await;

        let thread_store = cx.new(|cx| ThreadStore::new(cx));

        // Create the agent and connection
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));
        let connection = NativeAgentConnection(agent.clone());

        // Create a thread/session
        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection.clone()).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();

        let session_id = cx.update(|cx| acp_thread.read(cx).session_id().clone());

        // Select a model
        let selector = connection.model_selector(&session_id).unwrap();
        let model_id = AgentModelId::new("fake/fake");
        cx.update(|cx| selector.select_model(model_id.clone(), cx))
            .await
            .unwrap();

        // Verify the thread has the selected model
        agent.read_with(cx, |agent, _| {
            let session = agent.sessions.get(&session_id).unwrap();
            session.thread.read_with(cx, |thread, _| {
                assert_eq!(thread.model().unwrap().id().0, "fake");
            });
        });

        cx.run_until_parked();

        // Verify settings file was updated
        let settings_content = fs.load(paths::settings_file()).await.unwrap();
        let settings_json: serde_json::Value = serde_json::from_str(&settings_content).unwrap();

        // Check that the agent settings contain the selected model
        assert_eq!(
            settings_json["agent"]["default_model"]["model"],
            json!("fake")
        );
        assert_eq!(
            settings_json["agent"]["default_model"]["provider"],
            json!("fake")
        );

        // Register a thinking model and select it.
        cx.update(|cx| {
            let thinking_provider = Arc::new(FakeLanguageModelProvider::new(
                LanguageModelProviderId::from("fake-corp".to_string()),
                LanguageModelProviderName::from("Fake Corp".to_string()),
            ));
            thinking_provider.update_model("fake-thinking", |model| {
                model.name = LanguageModelName::from("Fake Thinking".to_string());
                model.supports_thinking = true;
            });
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(thinking_provider, cx);
            });
        });
        agent.update(cx, |agent, cx| agent.models.refresh_list(cx));

        let selector = connection.model_selector(&session_id).unwrap();
        cx.update(|cx| selector.select_model(AgentModelId::new("fake-corp/fake-thinking"), cx))
            .await
            .unwrap();
        cx.run_until_parked();

        // Verify enable_thinking was written to settings as true.
        let settings_content = fs.load(paths::settings_file()).await.unwrap();
        let settings_json: serde_json::Value = serde_json::from_str(&settings_content).unwrap();
        assert_eq!(
            settings_json["agent"]["default_model"]["enable_thinking"],
            json!(true),
            "selecting a thinking model should persist enable_thinking: true to settings"
        );
    }

    #[gpui::test]
    async fn test_thread_only_model_selection_leaves_pending_default_save_intact(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(paths::settings_file().parent().unwrap())
            .await
            .unwrap();
        fs.insert_file(paths::settings_file(), b"{}".to_vec()).await;
        let project = Project::test(fs.clone(), [], cx).await;

        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));
        let connection = NativeAgentConnection(agent.clone());

        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection.clone()).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();
        let session_id = cx.update(|cx| acp_thread.read(cx).session_id().clone());

        cx.update(|cx| {
            let thinking_provider = Arc::new(FakeLanguageModelProvider::new(
                LanguageModelProviderId::from("fake-corp".to_string()),
                LanguageModelProviderName::from("Fake Corp".to_string()),
            ));
            thinking_provider.update_model("fake-thinking", |model| {
                model.name = LanguageModelName::from("Fake Thinking".to_string());
                model.supports_thinking = true;
            });
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(thinking_provider, cx);
            });
        });
        agent.update(cx, |agent, cx| agent.models.refresh_list(cx));

        // The settings write for the first selection only runs once the file
        // loads. Making the thread thread-only and switching away before then
        // must not save the second model or leak its options into the first.
        let selector = connection.model_selector(&session_id).unwrap();
        cx.update(|cx| {
            selector
                .select_model(AgentModelId::new("fake-corp/fake-thinking"), cx)
                .detach_and_log_err(cx);
            selector.mark_thread_only(cx);
            selector
                .select_model(AgentModelId::new("fake/fake"), cx)
                .detach_and_log_err(cx);
        });
        cx.run_until_parked();

        agent.read_with(cx, |agent, _| {
            let session = agent.sessions.get(&session_id).unwrap();
            session.thread.read_with(cx, |thread, _| {
                assert_eq!(thread.model().unwrap().id().0, "fake");
                assert!(!thread.thinking_enabled());
            });
        });
        let settings_content = fs.load(paths::settings_file()).await.unwrap();
        let settings_json: serde_json::Value = serde_json::from_str(&settings_content).unwrap();
        assert_eq!(
            settings_json["agent"]["default_model"]["model"],
            json!("fake-thinking")
        );
        assert_eq!(
            settings_json["agent"]["default_model"]["enable_thinking"],
            json!(true)
        );
    }

    #[gpui::test]
    async fn test_select_model_updates_thinking_enabled(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(paths::settings_file().parent().unwrap())
            .await
            .unwrap();
        fs.insert_file(paths::settings_file(), b"{}".to_vec()).await;
        let project = Project::test(fs.clone(), [], cx).await;

        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));
        let connection = NativeAgentConnection(agent.clone());

        let acp_thread = cx
            .update(|cx| {
                Rc::new(connection.clone()).new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();
        let session_id = cx.update(|cx| acp_thread.read(cx).session_id().clone());

        // Register a second provider with a thinking model.
        cx.update(|cx| {
            let thinking_provider = Arc::new(FakeLanguageModelProvider::new(
                LanguageModelProviderId::from("fake-corp".to_string()),
                LanguageModelProviderName::from("Fake Corp".to_string()),
            ));
            thinking_provider.update_model("fake-thinking", |model| {
                model.name = LanguageModelName::from("Fake Thinking".to_string());
                model.supports_thinking = true;
            });
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(thinking_provider, cx);
            });
        });
        // Refresh the agent's model list so it picks up the new provider.
        agent.update(cx, |agent, cx| agent.models.refresh_list(cx));

        // Thread starts with thinking_enabled = false (the default).
        agent.read_with(cx, |agent, _| {
            let session = agent.sessions.get(&session_id).unwrap();
            session.thread.read_with(cx, |thread, _| {
                assert!(!thread.thinking_enabled(), "thinking defaults to false");
            });
        });

        // Select the thinking model via select_model.
        let selector = connection.model_selector(&session_id).unwrap();
        cx.update(|cx| selector.select_model(AgentModelId::new("fake-corp/fake-thinking"), cx))
            .await
            .unwrap();

        // select_model should have enabled thinking based on the model's supports_thinking().
        agent.read_with(cx, |agent, _| {
            let session = agent.sessions.get(&session_id).unwrap();
            session.thread.read_with(cx, |thread, _| {
                assert!(
                    thread.thinking_enabled(),
                    "select_model should enable thinking when model supports it"
                );
            });
        });

        // Switch back to the non-thinking model.
        let selector = connection.model_selector(&session_id).unwrap();
        cx.update(|cx| selector.select_model(AgentModelId::new("fake/fake"), cx))
            .await
            .unwrap();

        // select_model should have disabled thinking.
        agent.read_with(cx, |agent, _| {
            let session = agent.sessions.get(&session_id).unwrap();
            session.thread.read_with(cx, |thread, _| {
                assert!(
                    !thread.thinking_enabled(),
                    "select_model should disable thinking when model does not support it"
                );
            });
        });
    }

    #[gpui::test]
    async fn test_summarization_model_survives_transient_registry_clearing(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({ "a": {} })).await;
        let project = Project::test(fs.clone(), [], cx).await;

        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent =
            cx.update(|cx| NativeAgent::new(thread_store, Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        let acp_thread = cx
            .update(|cx| {
                connection.clone().new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());

        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });

        thread.read_with(cx, |thread, _| {
            assert!(
                thread.summarization_model().is_some(),
                "session should have a summarization model from the test registry"
            );
        });

        // Simulate what happens during a provider blip:
        // update_active_language_model_from_settings calls set_default_model(None)
        // when it can't resolve the model, clearing all fallbacks.
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.set_default_model(None, cx);
            });
        });
        cx.run_until_parked();

        thread.read_with(cx, |thread, _| {
            assert!(
                thread.summarization_model().is_some(),
                "summarization model should survive a transient default model clearing"
            );
        });
    }

    #[gpui::test]
    async fn test_loaded_thread_preserves_thinking_enabled(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({ "a": {} })).await;
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        // Register a thinking model.
        let thinking_provider = Arc::new(FakeLanguageModelProvider::new(
            LanguageModelProviderId::from("fake-corp".to_string()),
            LanguageModelProviderName::from("Fake Corp".to_string()),
        ));
        let thinking_model = thinking_provider.update_model("fake-thinking", |model| {
            model.name = LanguageModelName::from("Fake Thinking".to_string());
            model.supports_thinking = true;
        });
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(thinking_provider.clone(), cx);
            });
        });
        agent.update(cx, |agent, cx| agent.models.refresh_list(cx));

        // Create a thread and select the thinking model.
        let acp_thread = cx
            .update(|cx| {
                connection.clone().new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());

        let selector = connection.model_selector(&session_id).unwrap();
        cx.update(|cx| selector.select_model(AgentModelId::new("fake-corp/fake-thinking"), cx))
            .await
            .unwrap();

        // Verify thinking is enabled after selecting the thinking model.
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });
        thread.read_with(cx, |thread, _| {
            assert!(
                thread.thinking_enabled(),
                "thinking should be enabled after selecting thinking model"
            );
            assert!(!thread.is_thread_only());
        });
        cx.update(|cx| selector.mark_thread_only(cx));

        // Send a message so the thread gets persisted.
        let send = acp_thread.update(cx, |thread, cx| thread.send(vec!["Hello".into()], cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();

        thinking_provider.send_last_text(&thinking_model, "Response.");
        thinking_provider.end_last(&thinking_model);

        send.await.unwrap();
        cx.run_until_parked();

        // Close the session so it can be reloaded from disk.
        drop(thread);
        drop(acp_thread);
        release_dropped_entities(cx);
        agent.read_with(cx, |agent, _| {
            assert!(agent.sessions.is_empty());
        });

        // Reload the thread and verify thinking_enabled is still true.
        let reloaded_acp_thread = agent
            .update(cx, |agent, cx| {
                agent.open_thread(session_id.clone(), project.clone(), cx)
            })
            .await
            .unwrap();
        let reloaded_thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });
        reloaded_thread.read_with(cx, |thread, _| {
            assert!(
                thread.thinking_enabled(),
                "thinking_enabled should be preserved when reloading a thread with a thinking model"
            );
            assert!(thread.is_thread_only());
        });

        drop(reloaded_acp_thread);
    }

    #[gpui::test]
    async fn test_loaded_thread_preserves_model(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({ "a": {} })).await;
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        // Register a model where id() != name(), like real Anthropic models
        // (e.g. id="claude-sonnet-4-5-thinking-latest", name="Claude Sonnet 4.5 Thinking").
        let provider = Arc::new(FakeLanguageModelProvider::new(
            LanguageModelProviderId::from("fake-corp".to_string()),
            LanguageModelProviderName::from("Fake Corp".to_string()),
        ));
        let model = provider.update_model("custom-model-id", |model| {
            model.name = LanguageModelName::from("Custom Model Display Name".to_string());
        });
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
            });
        });
        agent.update(cx, |agent, cx| agent.models.refresh_list(cx));

        // Create a thread and select the model.
        let acp_thread = cx
            .update(|cx| {
                connection.clone().new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());

        let selector = connection.model_selector(&session_id).unwrap();
        cx.update(|cx| selector.select_model(AgentModelId::new("fake-corp/custom-model-id"), cx))
            .await
            .unwrap();

        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });
        thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread.model().unwrap().id().0.as_ref(),
                "custom-model-id",
                "model should be set before persisting"
            );
        });

        // Send a message so the thread gets persisted.
        let send = acp_thread.update(cx, |thread, cx| thread.send(vec!["Hello".into()], cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();

        provider.send_last_text(&model, "Response.");
        provider.end_last(&model);

        send.await.unwrap();
        cx.run_until_parked();

        // Close the session so it can be reloaded from disk.
        drop(thread);
        drop(acp_thread);
        release_dropped_entities(cx);
        agent.read_with(cx, |agent, _| {
            assert!(agent.sessions.is_empty());
        });

        // Reload the thread and verify the model was preserved.
        let reloaded_acp_thread = agent
            .update(cx, |agent, cx| {
                agent.open_thread(session_id.clone(), project.clone(), cx)
            })
            .await
            .unwrap();
        let reloaded_thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });
        reloaded_thread.read_with(cx, |thread, _| {
            let reloaded_model = thread
                .model()
                .expect("model should be present after reload");
            assert_eq!(
                reloaded_model.id().0.as_ref(),
                "custom-model-id",
                "reloaded thread should have the same model, not fall back to the default"
            );
        });

        drop(reloaded_acp_thread);
    }

    async fn persist_thread_with_fake_corp_model(
        cx: &mut TestAppContext,
    ) -> (
        Entity<NativeAgent>,
        Rc<NativeAgentConnection>,
        Entity<Project>,
        acp_v2::SessionId,
        Arc<FakeLanguageModelProvider>,
    ) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({ "a": {} })).await;
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        let provider = Arc::new(FakeLanguageModelProvider::new(
            LanguageModelProviderId::from("fake-corp".to_string()),
            LanguageModelProviderName::from("Fake Corp".to_string()),
        ));
        let model = provider.update_model("custom-model-id", |model| {
            model.name = LanguageModelName::from("Custom Model Display Name".to_string());
        });
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
            });
        });
        agent.update(cx, |agent, cx| agent.models.refresh_list(cx));

        let acp_thread = cx
            .update(|cx| {
                connection.clone().new_session(
                    project.clone(),
                    PathList::new(&[Path::new("/a")]),
                    cx,
                )
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());

        let selector = connection.model_selector(&session_id).unwrap();
        cx.update(|cx| selector.select_model(AgentModelId::new("fake-corp/custom-model-id"), cx))
            .await
            .unwrap();

        let send = acp_thread.update(cx, |thread, cx| thread.send(vec!["Hello".into()], cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();
        provider.send_last_text(&model, "Response.");
        provider.end_last(&model);
        send.await.unwrap();
        cx.run_until_parked();

        drop(acp_thread);
        release_dropped_entities(cx);

        (agent, connection, project, session_id, provider)
    }

    fn unregister_fake_corp(cx: &mut TestAppContext) {
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.unregister_provider(
                    LanguageModelProviderId::from("fake-corp".to_string()),
                    cx,
                );
            });
        });
    }

    #[gpui::test]
    async fn test_loaded_thread_resolves_model_when_provider_loads_late(cx: &mut TestAppContext) {
        init_test(cx);
        let (agent, _connection, project, session_id, provider) =
            persist_thread_with_fake_corp_model(cx).await;

        // Simulate a restart where the provider hasn't fetched its model list
        // yet, so the saved selection can't be resolved at load time.
        unregister_fake_corp(cx);

        let reloaded_acp_thread = agent
            .update(cx, |agent, cx| {
                agent.open_thread(session_id.clone(), project.clone(), cx)
            })
            .await
            .unwrap();
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });
        thread.read_with(cx, |thread, _| {
            assert!(
                thread.model().is_none(),
                "should not fall back to an unrelated model"
            );
        });

        // The original selection is persisted even while unresolved, so a save
        // during the window can't overwrite the user's choice with a fallback.
        let db_thread = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        let saved = db_thread.model.expect("selection should be persisted");
        assert_eq!(saved.provider, "fake-corp");
        assert_eq!(saved.model, "custom-model-id");

        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
            });
        });
        cx.run_until_parked();

        thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread
                    .model()
                    .expect("model should resolve once provider loads")
                    .id()
                    .0
                    .as_ref(),
                "custom-model-id"
            );
        });

        drop(reloaded_acp_thread);
    }

    #[gpui::test]
    async fn test_explicit_model_selection_cancels_pending(cx: &mut TestAppContext) {
        init_test(cx);
        let (agent, connection, project, session_id, provider) =
            persist_thread_with_fake_corp_model(cx).await;

        unregister_fake_corp(cx);

        let reloaded_acp_thread = agent
            .update(cx, |agent, cx| {
                agent.open_thread(session_id.clone(), project.clone(), cx)
            })
            .await
            .unwrap();
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });
        thread.read_with(cx, |thread, _| {
            assert!(thread.model().is_none());
        });

        // The user explicitly picks a different, available model.
        let other_provider = Arc::new(FakeLanguageModelProvider::new(
            LanguageModelProviderId::from("other-corp".to_string()),
            LanguageModelProviderName::from("Other Corp".to_string()),
        ));
        other_provider.update_model("other-model-id", |model| {
            model.name = LanguageModelName::from("Other Model".to_string());
        });
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(other_provider, cx);
            });
        });
        cx.run_until_parked();

        let selector = connection.model_selector(&session_id).unwrap();
        cx.update(|cx| selector.select_model(AgentModelId::new("other-corp/other-model-id"), cx))
            .await
            .unwrap();

        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.model().unwrap().id().0.as_ref(), "other-model-id");
        });

        // The original provider returning must not clobber the explicit choice.
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
            });
        });
        cx.run_until_parked();

        thread.read_with(cx, |thread, _| {
            assert_eq!(
                thread.model().unwrap().id().0.as_ref(),
                "other-model-id",
                "a late provider load must not override the explicit selection"
            );
        });

        drop(reloaded_acp_thread);
    }

    #[gpui::test]
    async fn test_loaded_thread_can_continue_after_saved_model_is_removed(cx: &mut TestAppContext) {
        init_test(cx);
        let (agent, connection, project, session_id, original_provider) =
            persist_thread_with_fake_corp_model(cx).await;
        original_provider.forbid_requests();

        // The same provider now offers Luna but no longer offers the saved model.
        unregister_fake_corp(cx);
        let provider = Arc::new(FakeLanguageModelProvider::new(
            LanguageModelProviderId::from("fake-corp".to_string()),
            LanguageModelProviderName::from("Fake Corp".to_string()),
        ));
        let luna = provider.update_model("gpt-6-luna", |model| {
            model.name = LanguageModelName::from("GPT-6 Luna".to_string());
        });
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
            });
        });
        cx.run_until_parked();

        let reloaded_acp_thread = agent
            .update(cx, |agent, cx| {
                agent.open_thread(session_id.clone(), project.clone(), cx)
            })
            .await
            .unwrap();
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        thread.read_with(cx, |thread, _| {
            assert!(thread.model().is_none());
        });

        let selector = connection.model_selector(&session_id).unwrap();
        let models = cx.update(|cx| selector.list_models(cx)).await.unwrap();
        let acp_thread::AgentModelList::Grouped(models) = models else {
            panic!("Unexpected model group");
        };
        let luna_id = AgentModelId::new("fake-corp/gpt-6-luna");
        assert!(models.values().flatten().any(|model| model.id == luna_id));
        let removed_model_id = AgentModelId::new("fake-corp/custom-model-id");
        assert!(
            !models
                .values()
                .flatten()
                .any(|model| model.id == removed_model_id)
        );

        cx.update(|cx| selector.select_model(luna_id, cx))
            .await
            .unwrap();
        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.model().unwrap().id(), luna.id());
        });

        let send =
            reloaded_acp_thread.update(cx, |thread, cx| thread.send(vec!["Continue.".into()], cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();

        let requests = provider.pending_completions_for(&luna);
        let [request] = requests.as_slice() else {
            panic!("Expected one continuation request to Luna");
        };
        let history = request_texts_after_system(&request.messages);
        let mut history = history.iter();
        assert!(history.any(|message| message.contains("Hello")));
        assert!(history.any(|message| message == "Response."));
        assert!(history.any(|message| message.contains("Continue.")));

        provider.send_last_text(&luna, "Continued with Luna.");
        provider.end_last(&luna);
        send.await.unwrap();
        cx.run_until_parked();

        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert_eq!(saved.model.unwrap().model, "gpt-6-luna");
        assert!(
            serde_json::to_string(&saved.messages)
                .unwrap()
                .contains("Continued with Luna.")
        );
    }

    #[gpui::test]
    async fn test_open_thread_can_continue_after_hosted_catalog_changes(cx: &mut TestAppContext) {
        use client::{Client, Credentials, RefreshLlmTokenListener, UserStore};
        use futures::AsyncReadExt as _;
        use http_client::{FakeHttpClient, Response};
        use language_models::provider::cloud::{CloudLanguageModelProvider, test_support};

        init_test(cx);
        let requests = Arc::new(parking_lot::Mutex::new(Vec::<serde_json::Value>::new()));
        let reject_claude = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let http = FakeHttpClient::create({
            let requests = requests.clone();
            let reject_claude = reject_claude.clone();
            move |mut request| {
                let requests = requests.clone();
                let reject_claude = reject_claude.clone();
                async move {
                    let body = match request.uri().path() {
                        "/client/users/me" => {
                            let mut user = client::test::make_get_authenticated_user_response(
                                42,
                                "student".into(),
                            );
                            user.plan.plan = cloud_api_types::KnownOrUnknown::Known(
                                cloud_api_types::Plan::ZedStudent,
                            );
                            let organization_id =
                                cloud_api_types::OrganizationId("org_student".into());
                            user.organizations.push(cloud_api_types::Organization {
                                id: organization_id.clone(),
                                name: "Student".into(),
                                is_personal: true,
                                ui_permissions: Default::default(),
                            });
                            user.default_organization_id = Some(organization_id);
                            serde_json::to_string(&user)?
                        }
                        "/client/llm_tokens" => json!({"token": "test-token"}).to_string(),
                        "/models" => json!({
                            "models": [],
                            "default_model": null,
                            "default_fast_model": null,
                            "recommended_models": [],
                        })
                        .to_string(),
                        "/completions" => {
                            let mut body = String::new();
                            request.body_mut().read_to_string(&mut body).await?;
                            let request: serde_json::Value = serde_json::from_str(&body)?;
                            let anthropic = request["model"] == "claude-opus-4-6";
                            requests.lock().push(request);
                            if anthropic && reject_claude.load(std::sync::atomic::Ordering::SeqCst)
                            {
                                return Ok(Response::builder().status(403).body(
                                    json!({"error": "This model is not available on your plan"})
                                        .to_string()
                                        .into(),
                                )?);
                            }
                            if anthropic {
                                [
                                    json!({"type": "message_start", "message": {"id": "msg_test", "type": "message", "role": "assistant", "content": [], "model": "claude-opus-4-6", "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 10, "output_tokens": 0}}}),
                                    json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
                                    json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Response."}}),
                                    json!({"type": "content_block_stop", "index": 0}),
                                    json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 1}}),
                                    json!({"type": "message_stop"}),
                                ].into_iter().map(|event| format!("{}\n", json!({"event": event})))
                                    .chain(std::iter::once(format!("{}\n", json!({"status": "stream_ended"}))))
                                    .collect()
                            } else {
                                format!(
                                    "{}\n{}\n{}\n",
                                    json!({"event": {"type": "response.output_text.delta", "item_id": "msg_luna", "output_index": 0, "delta": "Continued with Luna."}}),
                                    json!({"event": {"type": "response.completed", "response": {"id": "resp_luna", "status": "completed", "output": []}}}),
                                    json!({"status": "stream_ended"}),
                                )
                            }
                        }
                        "/count_tokens" => json!({"tokens": 10}).to_string(),
                        _ => {
                            return Ok(Response::builder()
                                .status(404)
                                .body("not mocked".into())?);
                        }
                    };
                    Ok(Response::builder()
                        .status(200)
                        .header(
                            cloud_llm_client::SERVER_SUPPORTS_STATUS_MESSAGES_HEADER_NAME,
                            "true",
                        )
                        .body(body.into())?)
                }
            }
        });
        let (client, provider) = cx.update(|cx| {
            cx.set_global(::db::AppDatabase::test_new());
            gpui_tokio::init(cx);
            let client = Client::new(Arc::new(clock::FakeSystemClock::new()), http, cx);
            client.override_authenticate(|cx| {
                cx.spawn(async |_| {
                    Ok(Credentials {
                        user_id: 42,
                        access_token: "test".into(),
                    })
                })
            });
            let users = cx.new(|cx| UserStore::new(client.clone(), cx));
            RefreshLlmTokenListener::register(client.clone(), users.clone(), cx);
            let provider = Arc::new(CloudLanguageModelProvider::new(users, client.clone(), cx));
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
            });
            (client, provider)
        });
        cx.update(|cx| cx.spawn(async move |cx| client.sign_in(false, cx).await))
            .await
            .unwrap();
        cx.run_until_parked();
        assert!(cx.read(|cx| provider.is_authenticated(cx)));

        let config = |id: &str| cloud_llm_client::LanguageModel {
            provider: if id == "claude-opus-4-6" {
                cloud_llm_client::LanguageModelProvider::Anthropic
            } else {
                cloud_llm_client::LanguageModelProvider::OpenAi
            },
            id: cloud_llm_client::LanguageModelId(id.into()),
            display_name: id.into(),
            is_latest: true,
            max_token_count: 200_000,
            max_token_count_in_max_mode: None,
            max_output_tokens: 8_192,
            supports_tools: true,
            supports_images: false,
            supports_thinking: false,
            supports_disabling_thinking: false,
            supports_fast_mode: false,
            supports_server_side_compaction: false,
            supported_effort_levels: Vec::new(),
            supports_streaming_tools: false,
            supports_parallel_tool_calls: false,
            is_disabled: false,
            disabled_reason: None,
        };
        let catalog = |id: &str| cloud_llm_client::ListModelsResponse {
            models: vec![config(id)],
            default_model: Some(cloud_llm_client::LanguageModelId(id.into())),
            default_fast_model: Some(cloud_llm_client::LanguageModelId(id.into())),
            recommended_models: Vec::new(),
        };
        let mut initial_catalog = catalog("claude-opus-4-6");
        initial_catalog.models.push(config("gpt-6-luna"));
        cx.update(|cx| test_support::update_models(&provider, initial_catalog, cx));
        cx.run_until_parked();

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({"a": {}})).await;
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let store = cx.new(ThreadStore::new);
        let agent = cx.update(|cx| NativeAgent::new(store, Templates::new(), fs, cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project, PathList::new(&[Path::new("/a")]), cx)
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let selector = connection.model_selector(&session_id).unwrap();
        cx.update(|cx| selector.select_model(AgentModelId::new("zed.dev/claude-opus-4-6"), cx))
            .await
            .unwrap();
        let profile_id = agent_settings::AgentProfileId("saved-claude".into());
        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            let mut profile = settings.profiles.values().next().unwrap().clone();
            profile.default_model = Some(LanguageModelSelection {
                provider: "zed.dev".to_string().into(),
                model: "claude-opus-4-6".into(),
                enable_thinking: false,
                effort: None,
                speed: None,
            });
            settings.profiles.insert(profile_id.clone(), profile);
            agent_settings::AgentSettings::override_global(settings, cx);
        });
        thread.update(cx, |thread, cx| thread.set_profile(profile_id.clone(), cx));
        acp_thread
            .update(cx, |thread, cx| thread.send(vec!["Hello".into()], cx))
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(requests.lock().len(), 1);
        assert!(!acp_thread.read_with(cx, |thread, _| thread.had_error()));

        // A plain access rejection does not itself update the allowed-model list.
        reject_claude.store(true, std::sync::atomic::Ordering::SeqCst);
        acp_thread
            .update(cx, |thread, cx| {
                thread.send(vec!["Before catalog refresh".into()], cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert!(acp_thread.read_with(cx, |thread, _| thread.had_error()));
        assert_eq!(requests.lock().len(), 2, "ordinary 403 must not retry");
        assert!(cx.read(|cx| {
            provider
                .provided_models(cx)
                .iter()
                .any(|model| model.id().0.as_ref() == "claude-opus-4-6")
        }));

        // Exercise the observable cloud-provider path without closing the session.
        cx.update(|cx| test_support::update_models(&provider, catalog("gpt-6-luna"), cx));
        cx.run_until_parked();
        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.model().unwrap().id().0.as_ref(), "claude-opus-4-6");
        });
        acp_thread
            .update(cx, |thread, cx| {
                thread.send(vec!["Try old model".into()], cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert!(acp_thread.read_with(cx, |thread, _| thread.had_error()));
        assert_eq!(
            requests.lock().len(),
            2,
            "removed model must not reach HTTP"
        );

        let acp_thread::AgentModelList::Grouped(models) =
            cx.update(|cx| selector.list_models(cx)).await.unwrap()
        else {
            panic!("Expected grouped models");
        };
        assert!(
            models
                .values()
                .flatten()
                .any(|model| model.id.as_ref() == "zed.dev/gpt-6-luna")
        );
        assert!(
            !models
                .values()
                .flatten()
                .any(|model| model.id.as_ref() == "zed.dev/claude-opus-4-6")
        );
        cx.update(|cx| selector.select_model(AgentModelId::new("zed.dev/gpt-6-luna"), cx))
            .await
            .unwrap();
        thread.update(cx, |thread, cx| {
            thread.set_profile(agent_settings::AgentProfileId::default(), cx);
            thread.set_profile(profile_id, cx);
            assert_eq!(thread.model().unwrap().id().0.as_ref(), "gpt-6-luna");
        });
        acp_thread
            .update(cx, |thread, cx| thread.send(vec!["Continue".into()], cx))
            .await
            .unwrap();
        cx.run_until_parked();
        assert!(!acp_thread.read_with(cx, |thread, _| thread.had_error()));
        {
            let requests = requests.lock();
            assert_eq!(requests.len(), 3);
            let continuation = requests.last().unwrap();
            assert_eq!(continuation["model"], "gpt-6-luna");
            let history = continuation["provider_request"]["input"].to_string();
            assert!(history.contains("Hello"));
            assert!(history.contains("Response."));
            assert!(history.contains("Continue"));
            assert!(history.find("Hello").unwrap() < history.find("Response.").unwrap());
            assert!(history.find("Response.").unwrap() < history.find("Continue").unwrap());
        }
        assert_eq!(
            thread
                .read_with(cx, |thread, _| thread.model().unwrap().id().0)
                .as_ref(),
            "gpt-6-luna"
        );
        let saved = thread.read_with(cx, |thread, cx| thread.to_db(cx)).await;
        assert_eq!(saved.model.unwrap().model, "gpt-6-luna");
        assert!(
            serde_json::to_string(&saved.messages)
                .unwrap()
                .contains("Continued with Luna.")
        );
    }

    #[gpui::test]
    async fn test_save_load_thread(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/",
            json!({
                "a": {
                    "b.md": "Lorem"
                }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });

        // Ensure empty threads are not saved, even if they get mutated.
        let model = fake.model("fake");
        let summary_model = fake.model("summary");
        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread.set_summarization_model(Some(summary_model.clone()), cx);
        });
        cx.run_until_parked();
        assert_eq!(thread_entries(&thread_store, cx), vec![]);

        let prompt = vec![
            acp_v2::ContentBlock::Text(acp_v2::TextContent::new("What does ").meta(
                acp_v2::Meta::from_iter([("source".into(), json!({"nested": [null, "retained"]}))]),
            )),
            acp_v2::ContentBlock::ResourceLink(
                acp_v2::ResourceLink::new(
                    "b.md",
                    MentionUri::File {
                        abs_path: path!("/a/b.md").into(),
                    }
                    .to_uri()
                    .to_string(),
                )
                .icons(vec![acp_v2::Icon::new("https://example.com/file.svg")])
                .annotations(
                    acp_v2::Annotations::new()
                        .audience(vec![acp_v2::Role::Other("_future-audience".into())]),
                ),
            ),
            " mean?".into(),
        ];
        let send = acp_thread.update(cx, |thread, cx| thread.send(prompt.clone(), cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();

        let request = fake.pending_completions_for(&model).pop().unwrap();
        let request_text = request_texts_after_system(&request.messages).join("\n");
        assert!(request_text.contains("What does "));
        assert!(request_text.contains("b.md"));
        assert!(request_text.contains(" mean?"));
        fake.send_text(&model, &request, "Lorem.");
        fake.send_event(
            &model,
            &request,
            LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
                input_tokens: 150,
                output_tokens: 75,
                ..Default::default()
            }),
        );
        fake.end_stream(&model, &request);
        cx.run_until_parked();
        let summary_request = fake.pending_completions_for(&summary_model).pop().unwrap();
        fake.send_text(
            &summary_model,
            &summary_request,
            format!("Explaining {}", path!("/a/b.md")),
        );
        fake.end_stream(&summary_model, &summary_request);

        send.await.unwrap();
        acp_thread.read_with(cx, |thread, _| {
            let Some(acp_thread::AgentThreadEntry::UserMessage(message)) = thread.entries().first()
            else {
                panic!("native prompt should retain its source");
            };
            assert_eq!(message.content.source_blocks(), prompt.as_slice());
        });
        let uri = MentionUri::File {
            abs_path: path!("/a/b.md").into(),
        }
        .to_uri();
        acp_thread.read_with(cx, |thread, cx| {
            assert_eq!(
                thread.to_markdown(cx),
                formatdoc! {"
                    ## User

                    What does [@b.md]({uri}) mean?

                    ## Assistant

                    Lorem.

                "}
            )
        });

        cx.run_until_parked();

        // Set a draft prompt with rich content blocks and scroll position
        // AFTER run_until_parked, so the only save that captures these
        // changes is the one performed by close_session itself.
        let draft_blocks = vec![
            acp_v2::ContentBlock::Text(acp_v2::TextContent::new("Check out ")),
            acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new("b.md", uri.to_string())),
            acp_v2::ContentBlock::Text(acp_v2::TextContent::new(" please")),
        ];
        acp_thread.update(cx, |thread, cx| {
            thread.set_draft_prompt(Some(draft_blocks.clone()), cx);
        });
        thread.update(cx, |thread, _cx| {
            thread.set_ui_scroll_position(Some(gpui::ListOffset {
                item_ix: 5,
                offset_in_item: gpui::px(12.5),
            }));
        });

        // Close the session so it can be reloaded from disk.
        drop(thread);
        drop(acp_thread);
        release_dropped_entities(cx);
        agent.read_with(cx, |agent, _| {
            assert_eq!(agent.sessions.keys().cloned().collect::<Vec<_>>(), []);
        });

        // Ensure the thread can be reloaded from disk.
        assert_eq!(
            thread_entries(&thread_store, cx),
            vec![(
                session_id.clone(),
                format!("Explaining {}", path!("/a/b.md"))
            )]
        );
        let acp_thread = agent
            .update(cx, |agent, cx| {
                agent.open_thread(session_id.clone(), project.clone(), cx)
            })
            .await
            .unwrap();
        acp_thread.read_with(cx, |thread, cx| {
            assert_eq!(
                thread.to_markdown(cx),
                formatdoc! {"
                    ## User

                    What does [@b.md]({uri}) mean?

                    ## Assistant

                    Lorem.

                "}
            )
        });

        // Ensure the draft prompt with rich content blocks survived the round-trip.
        acp_thread.read_with(cx, |thread, _| {
            assert_eq!(thread.draft_prompt(), Some(draft_blocks.as_slice()));
        });

        // Ensure token usage survived the round-trip.
        acp_thread.read_with(cx, |thread, _| {
            let usage = thread
                .token_usage()
                .expect("token usage should be restored after reload");
            assert_eq!(usage.input_tokens, 150);
            assert_eq!(usage.output_tokens, 75);
        });

        // Ensure scroll position survived the round-trip.
        acp_thread.read_with(cx, |thread, _| {
            let scroll = thread
                .ui_scroll_position()
                .expect("scroll position should be restored after reload");
            assert_eq!(scroll.item_ix, 5);
            assert_eq!(scroll.offset_in_item, gpui::px(12.5));
        });
    }

    #[gpui::test]
    async fn test_releasing_session_saves_thread(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/",
            json!({
                "a": {
                    "file.txt": "hello"
                }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });

        let model = fake.model("fake");
        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
        });

        // Send a message so the thread is non-empty (empty threads aren't saved).
        let send = acp_thread.update(cx, |thread, cx| thread.send(vec!["hello".into()], cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();

        fake.send_last_text(&model, "world");
        fake.end_last(&model);
        send.await.unwrap();
        cx.run_until_parked();

        // Set a draft prompt WITHOUT calling run_until_parked afterwards.
        // This means no observe-triggered save has run for this change.
        // The only way this data gets persisted is if close_session
        // itself performs the save.
        let draft_blocks = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            "unsaved draft",
        ))];
        acp_thread.update(cx, |thread, cx| {
            thread.set_draft_prompt(Some(draft_blocks.clone()), cx);
        });

        // Close the session immediately — no run_until_parked in between.
        drop(thread);
        drop(acp_thread);
        release_dropped_entities(cx);
        agent.read_with(cx, |agent, _| {
            assert!(agent.sessions.is_empty());
        });

        // Reopen and verify the draft prompt was saved.
        let reloaded = agent
            .update(cx, |agent, cx| {
                agent.open_thread(session_id.clone(), project.clone(), cx)
            })
            .await
            .unwrap();
        reloaded.read_with(cx, |thread, _| {
            assert_eq!(
                thread.draft_prompt(),
                Some(draft_blocks.as_slice()),
                "releasing the session must save the thread; draft prompt was lost"
            );
        });
    }

    #[gpui::test]
    async fn test_releasing_thread_releases_subagent_sessions_and_project(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/",
            json!({
                "a": {
                    "file.txt": "hello"
                }
            }),
        )
        .await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let warmup_project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        drop(warmup_project);
        release_dropped_entities(cx);

        let leak_snapshot = cx.update(|cx| cx.leak_detector_snapshot());
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let weak_project = project.downgrade();

        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
        let environment = NativeThreadEnvironment {
            agent: agent.downgrade(),
            thread: thread.downgrade(),
            acp_thread: acp_thread.downgrade(),
        };

        let first_subagent = cx
            .update(|cx| environment.create_subagent_thread("first".to_string(), None, cx))
            .unwrap();
        let second_subagent = cx
            .update(|cx| environment.create_subagent_thread("second".to_string(), None, cx))
            .unwrap();
        cx.run_until_parked();

        let session_ids = agent.read_with(cx, |agent, _| {
            let mut ids = agent
                .sessions
                .keys()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            ids.sort();
            ids
        });
        let mut expected_ids = vec![
            session_id.to_string(),
            first_subagent.id().to_string(),
            second_subagent.id().to_string(),
        ];
        expected_ids.sort();
        assert_eq!(session_ids, expected_ids);

        drop(first_subagent);
        drop(second_subagent);
        drop(environment);
        drop(thread);
        drop(acp_thread);
        drop(project);
        release_dropped_entities(cx);

        cx.update(|cx| cx.assert_no_new_leaks(&leak_snapshot));
        let (session_count, project_count) =
            agent.read_with(cx, |agent, _| (agent.sessions.len(), agent.projects.len()));
        assert_eq!(session_count, 0);
        assert_eq!(project_count, 0);
        assert!(weak_project.upgrade().is_none());
    }

    #[gpui::test]
    async fn test_only_created_subagents_are_registered_with_the_parent(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({ "a": {} })).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let new_session = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
            })
        };
        let parent = new_session(cx).await.unwrap();
        let unrelated = new_session(cx).await.unwrap();
        let parent_session_id = parent.read_with(cx, |thread, _| thread.session_id().clone());
        let unrelated_session_id = unrelated.read_with(cx, |thread, _| thread.session_id().clone());
        let environment = NativeThreadEnvironment {
            agent: agent.downgrade(),
            thread: cx
                .update(|cx| native_thread_for_session(&agent, &parent_session_id, cx))
                .downgrade(),
            acp_thread: parent.downgrade(),
        };

        let child = cx
            .update(|cx| environment.create_subagent_thread("child".to_string(), None, cx))
            .unwrap();
        cx.update(|cx| environment.resume_subagent_thread(child.id(), cx))
            .expect("resume the child");
        // Resuming a session the parent did not create, including itself, must not make
        // the parent own it: that would be a reference cycle or a self-update.
        cx.update(|cx| environment.resume_subagent_thread(unrelated_session_id, cx))
            .expect("resume an unrelated live session");
        cx.update(|cx| environment.resume_subagent_thread(parent_session_id, cx))
            .expect("resume the parent's own session");

        parent.read_with(cx, |parent, cx| {
            assert_eq!(
                parent
                    .subagents()
                    .map(|subagent| subagent.read(cx).session_id().clone())
                    .collect::<Vec<_>>(),
                [child.id()]
            );
        });
    }

    #[gpui::test]
    async fn test_save_burst_preserves_in_flight_write(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/",
            json!({
                "a": {
                    "file.txt": "hello"
                }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });

        let model = fake.model("fake");
        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
        });

        let send = acp_thread.update(cx, |thread, cx| thread.send(vec!["hello".into()], cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();

        fake.send_last_text(&model, "world");
        fake.end_last(&model);
        send.await.unwrap();
        cx.run_until_parked();

        let database = cx.update(|cx| ThreadsDatabase::connect(cx)).await.unwrap();

        let [first_draft, second_draft, third_draft] = ["draft one", "draft two", "draft three"]
            .map(|text| vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(text))]);

        let (first_gate_tx, first_gate_rx) = oneshot::channel();
        database.set_write_gate(first_gate_rx);
        set_draft_and_save(&agent, &acp_thread, &thread, first_draft.clone(), cx);
        cx.run_until_parked();

        set_draft_and_save(&agent, &acp_thread, &thread, second_draft, cx);
        set_draft_and_save(&agent, &acp_thread, &thread, third_draft.clone(), cx);
        cx.run_until_parked();

        let (second_gate_tx, second_gate_rx) = oneshot::channel();
        database.set_write_gate(second_gate_rx);
        first_gate_tx.send(()).ok();
        cx.run_until_parked();

        let db_thread = database
            .load_thread(session_id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            db_thread.draft_prompt,
            Some(first_draft),
            "save requests arriving during an in-flight write must not cancel it"
        );

        second_gate_tx.send(()).ok();
        cx.run_until_parked();

        let db_thread = database
            .load_thread(session_id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            db_thread.draft_prompt,
            Some(third_draft),
            "the save worker must persist the latest snapshot of a burst"
        );
    }

    #[gpui::test]
    async fn test_streaming_chunks_do_not_save_thread(cx: &mut TestAppContext) {
        let (turn, send) = StreamingTurn::start(cx).await;
        let saves_before_stream = turn.database.save_count();

        for chunk in ["one ", "two ", "three"] {
            turn.fake.send_last_text(&turn.model, chunk);
            cx.run_until_parked();
        }
        assert_eq!(
            turn.database.save_count(),
            saves_before_stream,
            "streamed chunks must not save the thread"
        );

        turn.fake.end_last(&turn.model);
        send.await.unwrap();
        cx.run_until_parked();
        assert!(turn.database.save_count() > saves_before_stream);
        assert_eq!(
            turn.saved_markdown().await,
            "## User\n\nhello\n\n## Assistant\n\none two three\n"
        );
    }

    #[gpui::test]
    async fn test_completed_message_saved_while_next_message_streams(cx: &mut TestAppContext) {
        let (turn, send) = StreamingTurn::start(cx).await;

        turn.fake.send_last_event(
            &turn.model,
            LanguageModelCompletionEvent::StartMessage {
                message_id: "first".into(),
            },
        );
        turn.fake.send_last_text(&turn.model, "first message");
        turn.fake.send_last_event(
            &turn.model,
            LanguageModelCompletionEvent::StartMessage {
                message_id: "second".into(),
            },
        );
        turn.fake.send_last_text(&turn.model, "second mess");
        cx.run_until_parked();
        assert_eq!(
            turn.saved_markdown().await,
            "## User\n\nhello\n\n## Assistant\n\nfirst message\n",
            "a completed message must be saved even while the next one streams"
        );

        turn.fake.send_last_text(&turn.model, "age");
        turn.fake.end_last(&turn.model);
        send.await.unwrap();
        cx.run_until_parked();
        assert_eq!(
            turn.saved_markdown().await,
            "## User\n\nhello\n\n## Assistant\n\nfirst message\n\n## Assistant\n\nsecond message\n"
        );
    }

    #[gpui::test]
    async fn test_cancelling_stream_saves_partial_message(cx: &mut TestAppContext) {
        let (turn, send) = StreamingTurn::start(cx).await;

        turn.fake.send_last_text(&turn.model, "partial");
        cx.run_until_parked();
        turn.acp_thread
            .update(cx, |thread, cx| thread.cancel(cx))
            .await
            .expect("cancellation succeeds");
        send.await.unwrap();
        cx.run_until_parked();
        assert_eq!(
            turn.saved_markdown().await,
            "## User\n\nhello\n\n## Assistant\n\npartial\n"
        );
    }

    #[gpui::test]
    async fn test_settings_changes_save_while_message_streams(cx: &mut TestAppContext) {
        let (turn, send) = StreamingTurn::start(cx).await;
        turn.fake.send_last_text(&turn.model, "one ");
        cx.run_until_parked();

        turn.thread.update(cx, |thread, cx| {
            thread.set_thinking_effort(Some("high".into()), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            turn.saved_thread().await.thinking_effort.as_deref(),
            Some("high")
        );

        turn.thread
            .update(cx, |thread, cx| thread.mark_thread_only(cx));
        cx.run_until_parked();
        assert!(turn.saved_thread().await.thread_only);

        turn.thread
            .update(cx, |thread, cx| thread.set_title("Renamed".into(), cx));
        cx.run_until_parked();
        assert_eq!(turn.saved_thread().await.title, "Renamed");

        let draft = vec![acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            "next prompt",
        ))];
        turn.acp_thread.update(cx, |acp_thread, cx| {
            acp_thread.set_draft_prompt(Some(draft.clone()), cx);
        });
        // The thread view notifies the thread after a draft edit to request a save.
        turn.thread.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(turn.saved_thread().await.draft_prompt, Some(draft));

        let saves_after_changes = turn.database.save_count();
        turn.fake.send_last_text(&turn.model, "two");
        cx.run_until_parked();
        assert_eq!(
            turn.database.save_count(),
            saves_after_changes,
            "streamed chunks after a saved change must not save the thread"
        );

        turn.fake.end_last(&turn.model);
        send.await.unwrap();
    }

    #[gpui::test]
    async fn test_token_usage_does_not_save_while_message_streams(cx: &mut TestAppContext) {
        let (turn, send) = StreamingTurn::start(cx).await;
        turn.fake.send_last_text(&turn.model, "one ");
        cx.run_until_parked();
        let saves_before_usage = turn.database.save_count();

        // Some providers, like Google, report usage with every streamed chunk.
        for output_tokens in [10, 20, 30] {
            turn.fake.send_last_event(
                &turn.model,
                LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
                    input_tokens: 100,
                    output_tokens,
                    ..Default::default()
                }),
            );
            cx.run_until_parked();
        }
        assert_eq!(turn.database.save_count(), saves_before_usage);

        turn.fake.end_last(&turn.model);
        send.await.unwrap();
        cx.run_until_parked();
        let expected_usage = language_model::TokenUsage {
            input_tokens: 100,
            output_tokens: 30,
            ..Default::default()
        };
        let saved_thread = turn.saved_thread().await;
        assert_eq!(saved_thread.cumulative_token_usage, expected_usage);
        assert_eq!(
            saved_thread
                .request_token_usage
                .into_values()
                .collect::<Vec<_>>(),
            vec![expected_usage]
        );
    }

    #[gpui::test]
    async fn test_token_usage_saved_when_message_ends_without_content(cx: &mut TestAppContext) {
        let (turn, send) = StreamingTurn::start(cx).await;
        // A titled thread doesn't generate a title when the turn ends, which
        // would otherwise save the thread.
        turn.thread
            .update(cx, |thread, cx| thread.set_title("Title".into(), cx));
        turn.send_start_message_with_usage(100);
        cx.run_until_parked();

        turn.fake.end_last(&turn.model);
        send.await.unwrap();
        cx.run_until_parked();
        assert_eq!(
            turn.saved_thread()
                .await
                .cumulative_token_usage
                .input_tokens,
            100
        );
    }

    #[gpui::test]
    async fn test_token_usage_saved_when_cancelled_before_content(cx: &mut TestAppContext) {
        let (turn, send) = StreamingTurn::start(cx).await;
        // A titled thread doesn't generate a title when the turn ends, which
        // would otherwise save the thread.
        turn.thread
            .update(cx, |thread, cx| thread.set_title("Title".into(), cx));
        turn.send_start_message_with_usage(100);
        cx.run_until_parked();

        turn.acp_thread
            .update(cx, |thread, cx| thread.cancel(cx))
            .await
            .expect("cancellation succeeds");
        send.await.unwrap();
        cx.run_until_parked();
        assert_eq!(
            turn.saved_thread()
                .await
                .cumulative_token_usage
                .input_tokens,
            100
        );
    }

    struct StreamingTurn {
        fake: Arc<FakeLanguageModelProvider>,
        model: LanguageModel,
        acp_thread: Entity<AcpThread>,
        thread: Entity<Thread>,
        session_id: acp_v2::SessionId,
        database: Arc<ThreadsDatabase>,
    }

    impl StreamingTurn {
        async fn start(
            cx: &mut TestAppContext,
        ) -> (Self, Task<Result<Option<acp_thread::SubmissionResponse>>>) {
            let fake = init_test(cx);
            let (_connection, agent, _project, acp_thread) = setup_native_agent_session(cx).await;
            let session_id = cx.update(|cx| acp_thread.read(cx).session_id().clone());
            let thread = cx.update(|cx| native_thread_for_session(&agent, &session_id, cx));
            let model = fake.model("fake");
            thread.update(cx, |thread, cx| thread.set_model(model.clone(), cx));
            let database = cx.update(|cx| ThreadsDatabase::connect(cx)).await.unwrap();

            let send = acp_thread.update(cx, |thread, cx| thread.send(vec!["hello".into()], cx));
            let send = cx.foreground_executor().spawn(send);
            cx.run_until_parked();

            let turn = Self {
                fake,
                model,
                acp_thread,
                thread,
                session_id,
                database,
            };
            (turn, send)
        }

        async fn saved_thread(&self) -> DbThread {
            self.database
                .load_thread(self.session_id.clone())
                .await
                .unwrap()
                .unwrap()
        }

        async fn saved_markdown(&self) -> String {
            crate::thread::messages_to_markdown(&self.saved_thread().await.messages)
        }

        /// Providers like Anthropic report usage before streaming any content.
        fn send_start_message_with_usage(&self, input_tokens: u64) {
            self.fake.send_last_event(
                &self.model,
                LanguageModelCompletionEvent::StartMessage {
                    message_id: "message".into(),
                },
            );
            self.fake.send_last_event(
                &self.model,
                LanguageModelCompletionEvent::UsageUpdate(language_model::TokenUsage {
                    input_tokens,
                    ..Default::default()
                }),
            );
        }
    }

    #[gpui::test]
    async fn test_thread_summary_releases_loaded_session(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/",
            json!({
                "a": {
                    "file.txt": "hello"
                }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });

        let model = fake.model("fake");
        let summary_model = fake.model("summary");
        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
            thread.set_summarization_model(Some(summary_model.clone()), cx);
        });

        let send = acp_thread.update(cx, |thread, cx| thread.send(vec!["hello".into()], cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();

        let request = fake.pending_completions_for(&model).pop().unwrap();
        fake.send_text(&model, &request, "world");
        fake.end_stream(&model, &request);
        send.await.unwrap();
        cx.run_until_parked();

        let summary = agent.update(cx, |agent, cx| {
            agent.thread_summary(session_id.clone(), project.clone(), cx)
        });
        cx.run_until_parked();

        let summary_request = fake.pending_completions_for(&summary_model).pop().unwrap();
        fake.send_text(&summary_model, &summary_request, "summary");
        fake.end_stream(&summary_model, &summary_request);

        assert_eq!(summary.await.unwrap(), "summary");
        cx.run_until_parked();

        agent.read_with(cx, |agent, _| {
            assert!(
                agent.sessions.contains_key(&session_id),
                "thread_summary should not close the active session"
            );
        });

        drop(thread);
        drop(acp_thread);
        release_dropped_entities(cx);

        agent.read_with(cx, |agent, _| {
            assert!(
                agent.sessions.is_empty(),
                "dropping the active session after thread_summary should unload it"
            );
        });
    }

    #[gpui::test]
    async fn test_loaded_sessions_keep_state_until_last_close(cx: &mut TestAppContext) {
        let fake = init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/",
            json!({
                "a": {
                    "file.txt": "hello"
                }
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/a").as_ref()], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
            })
            .await
            .unwrap();
        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });

        let model = fake.model("fake");
        thread.update(cx, |thread, cx| {
            thread.set_model(model.clone(), cx);
        });

        let send = acp_thread.update(cx, |thread, cx| thread.send(vec!["hello".into()], cx));
        let send = cx.foreground_executor().spawn(send);
        cx.run_until_parked();

        fake.send_last_text(&model, "world");
        fake.end_last(&model);
        send.await.unwrap();
        cx.run_until_parked();

        drop(thread);
        drop(acp_thread);
        release_dropped_entities(cx);
        agent.read_with(cx, |agent, _| {
            assert!(agent.sessions.is_empty());
        });

        let first_loaded_thread = cx.update(|cx| {
            connection.clone().load_session(
                session_id.clone(),
                project.clone(),
                PathList::new(&[Path::new("")]),
                None,
                cx,
            )
        });
        let second_loaded_thread = cx.update(|cx| {
            connection.clone().load_session(
                session_id.clone(),
                project.clone(),
                PathList::new(&[Path::new("")]),
                None,
                cx,
            )
        });

        let first_loaded_thread = first_loaded_thread.await.unwrap();
        let second_loaded_thread = second_loaded_thread.await.unwrap();

        cx.run_until_parked();

        assert_eq!(
            first_loaded_thread.entity_id(),
            second_loaded_thread.entity_id(),
            "concurrent loads for the same session should share one AcpThread"
        );

        drop(first_loaded_thread);
        release_dropped_entities(cx);

        agent.read_with(cx, |agent, _| {
            assert!(
                agent.sessions.contains_key(&session_id),
                "dropping one loaded handle should not drop shared session state"
            );
        });

        let follow_up = second_loaded_thread.update(cx, |thread, cx| {
            thread.send(vec!["still there?".into()], cx)
        });
        let follow_up = cx.foreground_executor().spawn(follow_up);
        cx.run_until_parked();

        fake.send_last_text(&model, "yes");
        fake.end_last(&model);
        follow_up.await.unwrap();
        cx.run_until_parked();

        second_loaded_thread.read_with(cx, |thread, cx| {
            assert_eq!(
                thread.to_markdown(cx),
                formatdoc! {"
                    ## User

                    hello

                    ## Assistant

                    world

                    ## User

                    still there?

                    ## Assistant

                    yes

                "}
            );
        });

        drop(second_loaded_thread);
        release_dropped_entities(cx);

        agent.read_with(cx, |agent, _| {
            assert!(agent.sessions.is_empty());
        });
    }

    #[gpui::test]
    async fn test_rapid_title_changes_do_not_loop(cx: &mut TestAppContext) {
        // Regression test: rapid title changes must not cause a propagation loop
        // between Thread and AcpThread via handle_thread_title_updated.
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/", json!({ "a": {} })).await;
        let project = Project::test(fs.clone(), [], cx).await;
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        let agent = cx
            .update(|cx| NativeAgent::new(thread_store.clone(), Templates::new(), fs.clone(), cx));
        let connection = Rc::new(NativeAgentConnection(agent.clone()));

        let acp_thread = cx
            .update(|cx| {
                connection
                    .clone()
                    .new_session(project.clone(), PathList::new(&[Path::new("")]), cx)
            })
            .await
            .unwrap();

        let session_id = acp_thread.read_with(cx, |thread, _| thread.session_id().clone());
        let thread = agent.read_with(cx, |agent, _| {
            agent.sessions.get(&session_id).unwrap().thread.clone()
        });

        let title_updated_count = Rc::new(std::cell::RefCell::new(0usize));
        cx.update(|cx| {
            let count = title_updated_count.clone();
            cx.subscribe(
                &thread,
                move |_entity: Entity<Thread>, _event: &TitleUpdated, _cx: &mut App| {
                    let new_count = {
                        let mut count = count.borrow_mut();
                        *count += 1;
                        *count
                    };
                    assert!(
                        new_count <= 2,
                        "TitleUpdated fired {new_count} times; \
                         title updates are looping"
                    );
                },
            )
            .detach();
        });

        thread.update(cx, |thread, cx| thread.set_title("first".into(), cx));
        thread.update(cx, |thread, cx| thread.set_title("second".into(), cx));

        cx.run_until_parked();

        thread.read_with(cx, |thread, _| {
            assert_eq!(thread.title(), Some("second".into()));
        });
        acp_thread.read_with(cx, |acp_thread, _| {
            assert_eq!(acp_thread.title(), Some("second".into()));
        });

        assert_eq!(*title_updated_count.borrow(), 2);
    }

    fn thread_entries(
        thread_store: &Entity<ThreadStore>,
        cx: &mut TestAppContext,
    ) -> Vec<(acp_v2::SessionId, String)> {
        thread_store.read_with(cx, |store, _| {
            store
                .entries()
                .map(|entry| (entry.id.clone(), entry.title.to_string()))
                .collect::<Vec<_>>()
        })
    }

    /// Returns the fake provider that serves the registry's default model.
    fn init_test(cx: &mut TestAppContext) -> Arc<FakeLanguageModelProvider> {
        env_logger::try_init().ok();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);

            LanguageModelRegistry::test(cx)
        })
    }

    #[test]
    fn test_strip_slash_command_prefix_keeps_inline_args() {
        // The bug being guarded against: skill slash invocation used to
        // discard the entire first text block, which threw away anything
        // the user typed on the same line as the command.
        assert_eq!(
            strip_slash_command_prefix("/fix-review #1, #2, #3"),
            "#1, #2, #3",
        );
    }

    #[test]
    fn test_strip_slash_command_prefix_preserves_newlines() {
        // Continuations across newlines are common when users compose
        // structured prompts; the first newline is the command terminator,
        // but everything after it must reach the model verbatim.
        assert_eq!(
            strip_slash_command_prefix("/fix-review\nline 1\nline 2"),
            "line 1\nline 2",
        );
    }

    #[test]
    fn test_strip_slash_command_prefix_command_only_is_empty() {
        assert_eq!(strip_slash_command_prefix("/fix-review"), "");
        assert_eq!(strip_slash_command_prefix("/fix-review "), "");
    }

    #[test]
    fn test_strip_slash_command_prefix_ignores_leading_whitespace() {
        assert_eq!(strip_slash_command_prefix("   /fix-review hello"), "hello",);
    }

    #[test]
    fn test_strip_slash_command_prefix_passes_through_non_command_text() {
        // Defense in depth: if somehow we're called with a non-slash-prefixed
        // block, the safe behavior is to return it unchanged rather than
        // silently mangling unrelated user text.
        assert_eq!(strip_slash_command_prefix("hello world"), "hello world",);
    }

    fn set_draft_and_save(
        agent: &Entity<NativeAgent>,
        acp_thread: &Entity<AcpThread>,
        thread: &Entity<Thread>,
        draft: Vec<acp_v2::ContentBlock>,
        cx: &mut TestAppContext,
    ) {
        acp_thread.update(cx, |acp_thread, cx| {
            acp_thread.set_draft_prompt(Some(draft), cx);
        });
        agent.update(cx, |agent, cx| {
            agent.save_thread(thread.clone(), cx);
        });
    }
}

fn mcp_message_content_to_acp_content_block(
    content: context_server::types::MessageContent,
) -> acp_v2::ContentBlock {
    match content {
        context_server::types::MessageContent::Text { text, annotations } => {
            acp_v2::ContentBlock::Text(
                acp_v2::TextContent::new(text).annotations(mcp_annotations_to_acp(annotations)),
            )
        }
        context_server::types::MessageContent::Image {
            data,
            mime_type,
            annotations,
        } => acp_v2::ContentBlock::Image(
            acp_v2::ImageContent::new(data, mime_type)
                .annotations(mcp_annotations_to_acp(annotations)),
        ),
        context_server::types::MessageContent::Audio {
            data,
            mime_type,
            annotations,
        } => acp_v2::ContentBlock::Audio(
            acp_v2::AudioContent::new(data, mime_type)
                .annotations(mcp_annotations_to_acp(annotations)),
        ),
        context_server::types::MessageContent::Resource {
            resource,
            annotations,
        } => {
            let mut link =
                acp_v2::ResourceLink::new(resource.uri.to_string(), resource.uri.to_string())
                    .annotations(mcp_annotations_to_acp(annotations));
            if let Some(mime_type) = resource.mime_type {
                link = link.mime_type(acp_v2::MediaType::new(mime_type));
            }
            acp_v2::ContentBlock::ResourceLink(link)
        }
    }
}

fn mcp_annotations_to_acp(
    annotations: Option<context_server::types::MessageAnnotations>,
) -> Option<acp_v2::Annotations> {
    annotations.map(|annotations| {
        acp_v2::Annotations::new()
            .audience(annotations.audience.map(|audience| {
                audience
                    .into_iter()
                    .map(|role| match role {
                        context_server::types::Role::User => acp_v2::Role::User,
                        context_server::types::Role::Assistant => acp_v2::Role::Assistant,
                    })
                    .collect::<Vec<_>>()
            }))
            .priority(annotations.priority)
    })
}
