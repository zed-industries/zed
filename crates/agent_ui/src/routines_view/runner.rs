//! Runs routines without you: a clock per workspace that starts each task agent when its
//! schedule matches, catches up on runs the app missed, and drives each run's thread until it
//! ends or stops at an action you have to approve.

use super::events;
use crate::agent_panel::CreateThreadOptions;
use crate::{Agent, AgentPanel, AgentThreadSource, ThreadId};
use acp_thread::{AcpThread, AgentThreadEntry, ToolCallStatus};
use agent::{AgentTool as _, NativeAgentConnection};
use agent_client_protocol::v2::schema as acp;
use agent_routines::{PendingApproval, RoutineRun, RoutineStore, RunStatus, RunTrigger};
use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Local, NaiveDateTime, Timelike as _, Utc};
use collections::{HashMap, HashSet};
use fs::Fs;
use futures::FutureExt as _;
use git_ui_core::worktree_service;
use gpui::{
    App, AppContext as _, AsyncWindowContext, Context, Entity, EntityId, Global, Task, WeakEntity,
    Window,
};
use i18n::t;
use project::Project;
use project::git_store::Repository;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use task_agents::{
    CronSchedule, MissedRuns, PermissionMode, RoutineEventKind, RoutineWorkspace, TaskAgent,
    TaskAgentSource, ToolPermissionRules, load_task_agents,
};
use util::ResultExt as _;
use workspace::Workspace;

const TICK: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_secs(60);
const THREAD_READY_TIMEOUT: Duration = Duration::from_secs(30);
const THREAD_READY_POLL: Duration = Duration::from_millis(100);
const RUN_POLL: Duration = Duration::from_secs(2);
/// Worktrees made for routines start with this, so their own workspaces don't run routines.
pub const ROUTINE_WORKTREE_PREFIX: &str = "rotina-";
const SUMMARY_CHARS: usize = 140;

/// Tools that change files; a read-only routine runs without them.
const WRITING_TOOLS: &[&str] = &[
    agent::EditFileTool::NAME,
    agent::WriteFileTool::NAME,
    agent::DeletePathTool::NAME,
    agent::MovePathTool::NAME,
    agent::CopyPathTool::NAME,
    agent::CreateDirectoryTool::NAME,
];

/// One runner per workspace window, found by the Rotinas tab to start runs by hand.
#[derive(Default)]
struct RoutineRunners(HashMap<EntityId, Entity<RoutineRunner>>);

impl Global for RoutineRunners {}

pub fn init(cx: &mut App) {
    cx.set_global(RoutineRunners::default());
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        let workspace_id = cx.entity_id();
        let runner = cx.new(|cx| RoutineRunner::new(workspace, window, cx));
        cx.default_global::<RoutineRunners>()
            .0
            .insert(workspace_id, runner);
        cx.on_release(move |_, cx| {
            cx.default_global::<RoutineRunners>()
                .0
                .remove(&workspace_id);
        })
        .detach();
    })
    .detach();
}

pub fn runner_for(workspace: &WeakEntity<Workspace>, cx: &App) -> Option<Entity<RoutineRunner>> {
    let id = workspace.upgrade()?.entity_id();
    cx.try_global::<RoutineRunners>()?.0.get(&id).cloned()
}

pub struct RoutineRunner {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    agents: Vec<TaskAgent>,
    /// Scheduled minutes up to this one have been handled.
    checked_until: NaiveDateTime,
    caught_up: bool,
    runs: HashMap<String, Task<()>>,
    /// Events count from here: what happened before the routines watched starts nothing.
    watching_since: Option<DateTime<Utc>>,
    /// The remote's tags at the first poll, so only new ones are events.
    known_tags: Option<HashSet<String>>,
    last_poll: Option<Instant>,
    _poll: Option<Task<()>>,
    _tick: Task<()>,
    _load: Task<()>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl RoutineRunner {
    fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let fs = project.read(cx).fs().clone();
        let tick = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let Ok(()) = this.update_in(cx, |this, window, cx| this.tick(window, cx)) else {
                    break;
                };
            }
        });
        let subscriptions = vec![
            cx.observe_global::<task_agents::TaskAgentsRevision>(|this, cx| this.reload(cx)),
            cx.subscribe(&project, |this, _, event, cx| {
                if matches!(
                    event,
                    project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_)
                ) {
                    this.reload(cx);
                }
            }),
        ];
        let mut this = Self {
            workspace: workspace.weak_handle(),
            project,
            fs,
            agents: Vec::new(),
            checked_until: Local::now().naive_local(),
            caught_up: false,
            runs: HashMap::default(),
            watching_since: None,
            known_tags: None,
            last_poll: None,
            _poll: None,
            _tick: tick,
            _load: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.reload(cx);
        this
    }

    /// A workspace opened on a routine's own worktree doesn't schedule anything: the window
    /// that started the run already does.
    fn is_routine_worktree(&self, cx: &App) -> bool {
        super::worktree_roots(&self.project, cx)
            .iter()
            .any(|(_, path)| is_routine_worktree_path(path))
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let roots = super::worktree_roots(&self.project, cx);
        let fs = self.fs.clone();
        self._load = cx.spawn(async move |this, cx| {
            let (agents, _) = load_task_agents(fs, roots).await;
            this.update(cx, |this, _| {
                this.agents = agents
                    .into_iter()
                    .filter(|agent| agent.enabled && agent.triggers.is_routine())
                    .collect();
            })
            .log_err();
        });
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(store) = RoutineStore::global(cx) else {
            return;
        };
        if !store.read(cx).is_loaded() || self.is_routine_worktree(cx) {
            return;
        }
        let now = Local::now().naive_local();
        if !self.caught_up {
            self.caught_up = true;
            let last_tick = store
                .read(cx)
                .last_tick()
                .map(|tick| tick.with_timezone(&Local).naive_local());
            if let Some(last_tick) = last_tick {
                self.catch_up(last_tick, self.checked_until, window, cx);
            }
        }
        if self
            .last_poll
            .is_none_or(|last_poll| last_poll.elapsed() >= POLL)
        {
            self.poll(window, cx);
        }
        let since = self.checked_until;
        self.checked_until = now;
        store.update(cx, |store, cx| store.set_last_tick(Utc::now(), cx));

        let due: Vec<(TaskAgent, usize, NaiveDateTime)> =
            self.agents
                .iter()
                .flat_map(|agent| {
                    agent.triggers.schedule.iter().enumerate().filter_map(
                        move |(index, schedule)| {
                            let cron = CronSchedule::parse(&schedule.cron).ok()?;
                            let at = cron.next_after(since)?;
                            (at <= now).then(|| (agent.clone(), index, at))
                        },
                    )
                })
                .collect();
        for (agent, index, at) in due {
            let schedule = &agent.triggers.schedule[index];
            let trigger = RunTrigger::Schedule {
                cron: schedule.cron.clone(),
            };
            let prompt = schedule.prompt.clone();
            let slot = slot_key(
                &agent,
                &format!("{}@{}", schedule.cron, at.format("%Y-%m-%dT%H:%M")),
            );
            self.start(agent, trigger, prompt, Some(slot), window, cx);
        }
    }

    /// Reads the project's repository and starts the routines whose events happened.
    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let watchers: Vec<TaskAgent> = self
            .agents
            .iter()
            .filter(|agent| !agent.triggers.events.is_empty())
            .cloned()
            .collect();
        if watchers.is_empty() {
            return;
        }
        let kinds: HashSet<RoutineEventKind> = watchers
            .iter()
            .flat_map(|agent| agent.triggers.events.iter().map(|event| event.on))
            .collect();
        let Some((repository, remote_name, _)) = repo_hosting::hosted_repository(&self.project, cx)
        else {
            return;
        };
        let repo_store = repo_hosting::RepoStore::global(cx);
        let (client, me) = {
            let repo_store = repo_store.read(cx);
            let Some(client) = repo_store.client_for(&repository) else {
                return;
            };
            let Some(account) = repo_store.account_for(&repository) else {
                return;
            };
            (client, account.user.id.clone())
        };
        let directory = super::worktree_roots(&self.project, cx)
            .into_iter()
            .next()
            .map(|(_, path)| path);
        let watching_since = *self.watching_since.get_or_insert_with(|| {
            RoutineStore::global(cx)
                .and_then(|store| store.read(cx).last_tick())
                .unwrap_or_else(Utc::now)
        });
        self.last_poll = Some(Instant::now());
        let needs_pull_requests = kinds.iter().any(|kind| {
            matches!(
                kind,
                RoutineEventKind::PrReviewRequested
                    | RoutineEventKind::PrUpdated
                    | RoutineEventKind::CiFailed
            )
        });
        let needs_pipelines = kinds.contains(&RoutineEventKind::CiFailed);
        let needs_tags = kinds.contains(&RoutineEventKind::TagCreated);
        self._poll = Some(cx.spawn_in(window, async move |this, cx| {
            let fetched = cx
                .background_spawn({
                    let repository = repository.clone();
                    async move {
                        let pull_requests = if needs_pull_requests {
                            client.list_open_pull_requests(&repository).await?
                        } else {
                            Vec::new()
                        };
                        let pipelines = if needs_pipelines {
                            client.list_pipelines(&repository).await?
                        } else {
                            Vec::new()
                        };
                        let tags = match (needs_tags, directory) {
                            (true, Some(directory)) => {
                                remote_tags(&directory, &remote_name).await.log_err()
                            }
                            _ => None,
                        };
                        anyhow::Ok((pull_requests, pipelines, tags))
                    }
                })
                .await;
            let (pull_requests, pipelines, tags) = match fetched {
                Ok(fetched) => fetched,
                Err(error) => {
                    log::warn!(
                        "routines: could not read {}/{}: {error:#}",
                        repository.owner,
                        repository.name
                    );
                    return;
                }
            };
            this.update_in(cx, |this, window, cx| {
                let new_tags = match (tags, this.known_tags.as_mut()) {
                    (Some(tags), Some(known)) => {
                        let new_tags: Vec<String> = tags
                            .into_iter()
                            .filter(|tag| known.insert(tag.clone()))
                            .collect();
                        new_tags
                    }
                    (Some(tags), None) => {
                        this.known_tags = Some(tags.into_iter().collect());
                        Vec::new()
                    }
                    (None, _) => Vec::new(),
                };
                let snapshot = events::RepositorySnapshot {
                    pull_requests,
                    pipelines,
                    new_tags,
                };
                this.start_events(
                    &watchers,
                    &repository,
                    &snapshot,
                    &me,
                    watching_since,
                    window,
                    cx,
                );
            })
            .log_err();
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn start_events(
        &mut self,
        watchers: &[TaskAgent],
        repository: &repo_hosting::api::RemoteRepository,
        snapshot: &events::RepositorySnapshot,
        me: &str,
        watching_since: DateTime<Utc>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = Utc::now();
        let local_now = Local::now().naive_local();
        for agent in watchers {
            // Events wait out the quiet hours instead of being skipped: their slot stays free.
            let quiet = agent
                .limits
                .quiet_hours()
                .ok()
                .flatten()
                .is_some_and(|quiet| quiet.contains(local_now));
            if quiet {
                continue;
            }
            for event in &agent.triggers.events {
                let detected = events::detect(event, repository, snapshot, me, watching_since, now);
                for detected in detected {
                    let slot = slot_key(agent, &format!("event:{}", detected.key));
                    let prompt = if event.prompt.trim().is_empty() {
                        detected.context.clone()
                    } else {
                        format!("{}\n\n{}", event.prompt.trim(), detected.context)
                    };
                    let trigger = RunTrigger::Event {
                        event: detected.kind,
                        subject: detected.subject,
                    };
                    self.start(agent.clone(), trigger, prompt, Some(slot), window, cx);
                }
            }
        }
    }

    /// Runs once each routine whose schedule passed while the app was closed, when its
    /// `missed` rule says so.
    fn catch_up(
        &mut self,
        last_tick: NaiveDateTime,
        started: NaiveDateTime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let missed: Vec<(TaskAgent, String, String)> = self
            .agents
            .iter()
            .filter(|agent| agent.limits.missed == MissedRuns::RunOnce)
            .filter_map(|agent| {
                agent.triggers.schedule.iter().find_map(|schedule| {
                    let cron = CronSchedule::parse(&schedule.cron).ok()?;
                    let at = cron.next_after(last_tick)?;
                    (at < started.with_second(0)?).then(|| {
                        (
                            agent.clone(),
                            schedule.cron.clone(),
                            schedule.prompt.clone(),
                        )
                    })
                })
            })
            .collect();
        for (agent, cron, prompt) in missed {
            let slot = slot_key(
                &agent,
                &format!("missed@{}", last_tick.format("%Y-%m-%dT%H:%M")),
            );
            self.start(
                agent,
                RunTrigger::Missed { cron },
                prompt,
                Some(slot),
                window,
                cx,
            );
        }
    }

    /// Starts the agent now, as "Rodar agora" does.
    pub fn run_now(&mut self, agent: TaskAgent, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = agent
            .triggers
            .schedule
            .iter()
            .map(|schedule| schedule.prompt.clone())
            .chain(
                agent
                    .triggers
                    .events
                    .iter()
                    .map(|event| event.prompt.clone()),
            )
            .find(|prompt| !prompt.trim().is_empty())
            .unwrap_or_default();
        self.start(agent, RunTrigger::Manual, prompt, None, window, cx);
    }

    /// Records the run and drives it in the background. Paused routines, quiet hours and the
    /// daily limits keep runs without you from starting; runs you start yourself skip them.
    pub fn start(
        &mut self,
        agent: TaskAgent,
        trigger: RunTrigger,
        prompt: String,
        slot: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(store) = RoutineStore::global(cx) else {
            return;
        };
        let manual = matches!(trigger, RunTrigger::Manual);
        let now = Local::now().naive_local();
        let mut run = RoutineRun::new(&agent, trigger, Utc::now());
        run.slot = slot.clone();
        {
            let store = store.read(cx);
            if let Some(slot) = &slot
                && store.has_slot(slot)
            {
                return;
            }
            if !manual {
                if store.is_paused(&agent.id) {
                    return;
                }
                match agent.limits.quiet_hours() {
                    Ok(Some(quiet)) if quiet.contains(now) => {
                        log::info!("routine /{} skipped: quiet hours", agent.command);
                        return;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        run.status = RunStatus::Failed;
                        run.error = Some(format!("{error:#}"));
                    }
                }
                let (runs, tokens) = store.usage_on(&agent.id, now.date());
                let over_runs = agent.limits.runs_per_day.is_some_and(|limit| runs >= limit);
                let over_tokens = agent
                    .limits
                    .tokens_per_day
                    .is_some_and(|limit| tokens >= limit);
                if run.status == RunStatus::Running && (over_runs || over_tokens) {
                    run.status = RunStatus::Skipped;
                    if matches!(run.trigger, RunTrigger::Event { .. }) {
                        // The event's slot stays free, so it starts once the limit resets;
                        // the timeline says so once a day.
                        run.slot = None;
                        let already_said = store.runs_on(now.date()).iter().any(|earlier| {
                            earlier.agent_id == agent.id
                                && earlier.status == RunStatus::Skipped
                                && matches!(earlier.trigger, RunTrigger::Event { .. })
                        });
                        if already_said {
                            return;
                        }
                        run.error = Some(t!("agent_ui.routines.error.events_waiting").to_string());
                    } else {
                        run.error = Some(t!("agent_ui.routines.error.daily_limit").to_string());
                    }
                }
            }
        }
        let should_run = run.status == RunStatus::Running;
        let run_id = store.update(cx, |store, cx| store.start_run(run, cx));
        if !should_run {
            return;
        }

        let workspace = self.workspace.clone();
        let worktree_source = worktree_source(&self.project, &agent, cx);
        let task = cx.spawn_in(window, {
            let run_id = run_id.clone();
            async move |this, cx| {
                let result = match worktree_source {
                    Ok(worktree_source) => {
                        drive_run(&workspace, &run_id, agent, prompt, worktree_source, cx).await
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    log::error!("routine run {run_id} failed: {error:#}");
                    cx.update(|_, cx| {
                        if let Some(store) = RoutineStore::global(cx) {
                            store.update(cx, |store, cx| {
                                store.update_run(
                                    &run_id,
                                    |run| {
                                        run.status = RunStatus::Failed;
                                        run.error = Some(format!("{error:#}"));
                                        run.pending = None;
                                    },
                                    cx,
                                )
                            });
                        }
                    })
                    .log_err();
                }
                this.update(cx, |this, _| {
                    this.runs.remove(&run_id);
                })
                .log_err();
            }
        });
        self.runs.insert(run_id, task);
    }

    /// Drops a waiting run: its thread is cancelled and the run ends as failed.
    pub fn discard(&mut self, run_id: &str, cx: &mut Context<Self>) {
        self.end_run(
            run_id,
            t!("agent_ui.routines.error.discarded").to_string(),
            cx,
        );
    }

    /// Stops a run in progress, the same way as [`Self::discard`] but saying who stopped it.
    pub fn stop(&mut self, run_id: &str, cx: &mut Context<Self>) {
        self.end_run(
            run_id,
            t!("agent_ui.routines.error.stopped_by_you").to_string(),
            cx,
        );
    }

    fn end_run(&mut self, run_id: &str, error: String, cx: &mut Context<Self>) {
        self.runs.remove(run_id);
        if let Some(store) = RoutineStore::global(cx) {
            store.update(cx, |store, cx| {
                store.update_run(
                    run_id,
                    |run| {
                        run.status = RunStatus::Failed;
                        run.error = Some(error);
                        run.pending = None;
                        run.ended_by_user = true;
                    },
                    cx,
                )
            });
        }
    }
}

/// The remote's tags, without asking for credentials: a remote that needs them just has no
/// tag events.
async fn remote_tags(directory: &std::path::Path, remote_name: &str) -> Result<Vec<String>> {
    let output = util::command::new_command("git")
        .args(["ls-remote", "--tags", remote_name])
        .current_dir(directory)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .context("could not run git ls-remote")?;
    anyhow::ensure!(
        output.status.success(),
        "git ls-remote failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(events::parse_remote_tags(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Where a routine's worktree is made from.
enum WorktreeSource {
    /// The repositories of the project's folders, as the "new worktree" action makes them.
    Project,
    /// Repositories inside a project folder that isn't one itself.
    Repositories(Vec<Entity<Repository>>),
}

/// `None` when the routine works on the project as it is: read-only, or a project with no
/// repository to make a worktree from.
fn worktree_source(
    project: &Entity<Project>,
    agent: &TaskAgent,
    cx: &App,
) -> Result<Option<WorktreeSource>> {
    if agent.limits.workspace != RoutineWorkspace::Worktree {
        return Ok(None);
    }
    let project = project.read(cx);
    let (root_repositories, _) = worktree_service::classify_worktrees(project, cx);
    if !root_repositories.is_empty() {
        return Ok(Some(WorktreeSource::Project));
    }
    let nested = worktree_service::nested_repositories(project, cx);
    let repository_name = |repository: &Entity<Repository>| {
        repository
            .read(cx)
            .work_directory_abs_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let chosen = match (agent.limits.repo.as_deref(), nested.as_slice()) {
        (_, []) => return Ok(None),
        (Some(wanted), _) => nested
            .iter()
            .find(|repository| repository_name(repository) == wanted)
            .with_context(|| t!("agent_ui.routines.error.repo_missing", repo = wanted))?,
        (None, [only]) => only,
        (None, _) => {
            let names: Vec<String> = nested.iter().map(repository_name).collect();
            return Err(anyhow!(t!(
                "agent_ui.routines.error.choose_repo",
                repos = names.join(", ")
            )));
        }
    };
    Ok(Some(WorktreeSource::Repositories(vec![chosen.clone()])))
}

/// Linked worktrees live at `<worktrees>/<name>/<project>`, so the routine's name is a folder
/// above the root.
fn is_routine_worktree_path(path: &std::path::Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| name.starts_with(ROUTINE_WORKTREE_PREFIX))
    })
}

/// Identifies one scheduled run across windows, so two windows of the same project don't both
/// start it.
fn slot_key(agent: &TaskAgent, moment: &str) -> String {
    let owner = match &agent.source {
        TaskAgentSource::Project { worktree_root_name }
        | TaskAgentSource::Imported { worktree_root_name } => worktree_root_name.to_string(),
        TaskAgentSource::Personal => "personal".to_string(),
    };
    format!("{owner}/{}/{moment}", agent.command)
}

/// The agent as a routine runs it: actions that leave the app always ask first, and a read-only
/// routine can't change files.
pub fn routine_agent(mut agent: TaskAgent, in_worktree: bool) -> TaskAgent {
    let confirm = |agent: &mut TaskAgent, tool: &str| {
        let rules = agent.permissions.entry(tool.to_string()).or_default();
        if rules.default != Some(PermissionMode::Deny) {
            rules.default = Some(PermissionMode::Confirm);
        }
    };
    for action in agent.limits.ask_before() {
        match action.as_str() {
            "post_review" => {
                confirm(&mut agent, "repo_pr_comment");
                confirm(&mut agent, "repo_pr_line_comment");
            }
            "open_pr" => confirm(&mut agent, "repo_create_pr"),
            "move_task" => {
                confirm(&mut agent, "clickup_set_status");
                confirm(&mut agent, "clickup_comment");
                confirm(&mut agent, "clickup_create_task");
            }
            "push" => {
                let rules: &mut ToolPermissionRules = agent
                    .permissions
                    .entry(agent::TerminalTool::NAME.to_string())
                    .or_default();
                for pattern in [r"\bgit\s+push\b", r"\bgh\s+pr\s+(create|merge)\b"] {
                    if !rules.confirm.iter().any(|existing| existing == pattern) {
                        rules.confirm.push(pattern.to_string());
                    }
                }
            }
            other => confirm(&mut agent, other),
        }
    }
    if !in_worktree && agent.limits.workspace == RoutineWorkspace::ReadOnly {
        for tool in WRITING_TOOLS {
            agent.tools.insert(tool.to_string(), false);
        }
    }
    agent
}

fn routine_prompt(
    agent: &TaskAgent,
    prompt: &str,
    trigger: &RunTrigger,
    worktree: Option<&PathBuf>,
) -> String {
    let mut text = String::new();
    text.push_str(&t!(
        "agent_ui.routines.prompt.preamble",
        trigger = super::describe_trigger(trigger)
    ));
    if let Some(worktree) = worktree {
        text.push_str("\n\n");
        text.push_str(&t!(
            "agent_ui.routines.prompt.worktree",
            path = worktree.display()
        ));
    }
    text.push_str("\n\n");
    if prompt.trim().is_empty() {
        text.push_str(&t!("agent_ui.routines.prompt.default", name = agent.name));
    } else {
        text.push_str(prompt.trim());
    }
    text
}

async fn drive_run(
    workspace: &WeakEntity<Workspace>,
    run_id: &str,
    agent: TaskAgent,
    prompt: String,
    worktree_source: Option<WorktreeSource>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let started = Local::now();
    let (panel, worktree) = if let Some(worktree_source) = worktree_source {
        let name = format!(
            "{ROUTINE_WORKTREE_PREFIX}{}-{}",
            agent.command,
            started.format("%Y%m%d-%H%M")
        );
        let action = zed_actions::CreateWorktree {
            worktree_name: Some(name),
            branch_target: zed_actions::NewWorktreeBranchTarget::CurrentBranch,
        };
        let creation = workspace.update_in(cx, |workspace, window, cx| match worktree_source {
            WorktreeSource::Project => {
                worktree_service::create_worktree_workspace(workspace, &action, window, None, cx)
            }
            WorktreeSource::Repositories(repositories) => {
                worktree_service::create_worktree_workspace_for_repositories(
                    workspace,
                    &action,
                    repositories,
                    window,
                    cx,
                )
            }
        })?;
        let created = creation
            .await
            .context("could not create the routine's worktree")?;
        let (panel, path) = cx.update(|_, cx| {
            let workspace = created.workspace.read(cx);
            let path = workspace
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .find_map(|worktree| {
                    worktree
                        .read(cx)
                        .as_local()
                        .map(|local| local.abs_path().to_path_buf())
                });
            (workspace.panel::<AgentPanel>(cx), path)
        })?;
        (
            panel.context("the worktree's workspace has no Agent panel")?,
            path,
        )
    } else {
        let panel = workspace.update(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx))?;
        (panel.context("the Agent panel is not open")?, None)
    };

    let trigger = cx.update(|_, cx| {
        RoutineStore::global(cx)
            .and_then(|store| store.read(cx).run(run_id).map(|run| run.trigger.clone()))
    })?;
    let trigger = trigger.context("the routine run is gone")?;
    let title = t!(
        "agent_ui.routines.thread_title",
        name = agent.name,
        reason = super::describe_trigger(&trigger),
        time = started.format("%H:%M")
    )
    .to_string();
    let thread_id = cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.create_thread_with_options(
                CreateThreadOptions {
                    title: Some(title.clone().into()),
                    agent: Some(Agent::NativeAgent),
                    model: agent.model.clone(),
                    ..Default::default()
                },
                AgentThreadSource::AgentPanel,
                window,
                cx,
            )
        })
    })?;
    update_run(run_id, cx, |run| {
        run.thread_id = Some(thread_id.to_key_string());
        run.worktree = worktree.clone();
    })?;
    // Threads a routine starts are read later, by someone who did not ask for them: the
    // thread's context note says which routine ran, why and on what.
    let scope = workspace.update(cx, |workspace, cx| {
        workspace
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .find_map(|worktree| {
                worktree
                    .read(cx)
                    .as_local()
                    .map(|local| local.abs_path().to_path_buf())
            })
            .map_or(notes::NoteScope::Global, notes::NoteScope::Project)
    })?;
    let description = thread_description(
        &agent,
        &prompt,
        &trigger,
        worktree.as_ref(),
        &started.format("%d/%m %H:%M").to_string(),
    );
    save_thread_context(&thread_id, &title, description.clone(), scope.clone(), cx).await;

    let acp_thread = wait_for_root_thread(&panel, thread_id, cx).await?;
    let (connection, native_thread) = cx.update(|_, cx| {
        let connection = acp_thread
            .read(cx)
            .connection()
            .clone()
            .downcast::<NativeAgentConnection>()
            .context("the routine's thread is not an Asylum Agent thread")?;
        let session_id = acp_thread.read(cx).session_id().clone();
        let native_thread = connection
            .thread(&session_id, cx)
            .context("the routine's session is gone")?;
        anyhow::Ok((connection, native_thread))
    })??;
    let routine = routine_agent(agent.clone(), worktree.is_some());
    cx.update(|_, cx| {
        native_thread.update(cx, |thread, cx| thread.set_task_agent(Some(routine), cx));
    })?;

    let text = routine_prompt(&agent, &prompt, &trigger, worktree.as_ref());
    let content = vec![acp::ContentBlock::Text(acp::TextContent::new(text))];
    let mut completion = cx
        .update(|_, cx| connection.send_and_wait_for_completion(acp_thread.clone(), content, cx))?
        .fuse();
    let stop_reason = loop {
        let mut tick = cx.background_executor().timer(RUN_POLL).fuse();
        futures::select_biased! {
            result = completion => break result?,
            _ = tick => {
                let (pending, tokens) = cx.update(|_, cx| {
                    (
                        pending_approval(acp_thread.read(cx), cx),
                        total_tokens(native_thread.read(cx)),
                    )
                })?;
                update_run(run_id, cx, |run| {
                    run.tokens = tokens;
                    match pending {
                        Some(pending) => {
                            run.status = RunStatus::WaitingForYou;
                            run.pending = Some(pending);
                        }
                        None if run.status == RunStatus::WaitingForYou => {
                            run.status = RunStatus::Running;
                            run.pending = None;
                        }
                        None => {}
                    }
                })?;
            }
        }
    };
    let (summary, tokens) = cx.update(|_, cx| {
        (
            last_assistant_line(acp_thread.read(cx), cx),
            total_tokens(native_thread.read(cx)),
        )
    })?;
    let result = match (&stop_reason, &summary) {
        (acp::StopReason::EndTurn, Some(summary)) => {
            t!("agent_ui.routines.description.done", summary = summary).to_string()
        }
        (acp::StopReason::EndTurn, None) => {
            t!("agent_ui.routines.description.done_silent").to_string()
        }
        _ => t!("agent_ui.routines.description.stopped").to_string(),
    };
    save_thread_context(
        &thread_id,
        &title,
        format!("{description}\n\n{result}"),
        scope,
        cx,
    )
    .await;
    update_run(run_id, cx, |run| {
        run.tokens = tokens;
        run.pending = None;
        run.summary = summary;
        run.status = match stop_reason {
            acp::StopReason::EndTurn => RunStatus::Succeeded,
            acp::StopReason::Cancelled => {
                run.error = Some(t!("agent_ui.routines.error.cancelled").to_string());
                RunStatus::Failed
            }
            _ => {
                run.error = Some(t!("agent_ui.routines.error.stopped").to_string());
                RunStatus::Failed
            }
        };
    })?;
    Ok(())
}

/// The context note of a routine's thread, in the interface language.
fn thread_description(
    agent: &TaskAgent,
    prompt: &str,
    trigger: &RunTrigger,
    worktree: Option<&PathBuf>,
    started: &str,
) -> String {
    let task = if prompt.trim().is_empty() {
        t!("agent_ui.routines.prompt.default", name = agent.name).to_string()
    } else {
        prompt.trim().to_string()
    };
    let place = match worktree {
        Some(path) => t!(
            "agent_ui.routines.description.worktree",
            path = path.display()
        ),
        None => t!("agent_ui.routines.description.checkout"),
    };
    [
        t!(
            "agent_ui.routines.description.intro",
            name = agent.name,
            command = agent.command,
            started = started,
            reason = super::describe_trigger(trigger)
        )
        .to_string(),
        t!("agent_ui.routines.description.task", task = task).to_string(),
        place.to_string(),
    ]
    .join("\n\n")
}

async fn save_thread_context(
    thread_id: &ThreadId,
    title: &str,
    body: String,
    scope: notes::NoteScope,
    cx: &mut AsyncWindowContext,
) {
    let saving = cx.update(|_, cx| {
        notes::NotesStore::global(cx).update(cx, |store, cx| {
            store.save_thread_context(
                thread_id.to_key_string(),
                title.to_string(),
                body,
                scope,
                cx,
            )
        })
    });
    if let Some(task) = saving.log_err() {
        task.await.log_err();
    }
}

fn update_run(
    run_id: &str,
    cx: &mut AsyncWindowContext,
    update: impl FnOnce(&mut RoutineRun),
) -> Result<()> {
    cx.update(|_, cx| {
        let store = RoutineStore::global(cx).ok_or_else(|| anyhow!("routines are not set up"))?;
        store.update(cx, |store, cx| store.update_run(run_id, update, cx));
        anyhow::Ok(())
    })?
}

fn total_tokens(thread: &agent::Thread) -> u64 {
    let usage = thread.cumulative_token_usage();
    usage.input_tokens
        + usage.output_tokens
        + usage.cache_creation_input_tokens
        + usage.cache_read_input_tokens
}

/// The first tool call waiting for your confirmation, as the card in "Precisa de você" shows it.
fn pending_approval(thread: &AcpThread, cx: &App) -> Option<PendingApproval> {
    thread.entries().iter().find_map(|entry| match entry {
        AgentThreadEntry::ToolCall(call)
            if matches!(call.status(), ToolCallStatus::WaitingForConfirmation) =>
        {
            let label = call.label.read(cx).source().trim().to_string();
            Some(PendingApproval {
                title: if label.is_empty() {
                    call.name
                        .clone()
                        .map(|name| name.to_string())
                        .unwrap_or_default()
                } else {
                    label
                },
                detail: t!("agent_ui.routines.pending_detail").to_string(),
            })
        }
        _ => None,
    })
}

fn last_assistant_line(thread: &AcpThread, cx: &App) -> Option<String> {
    thread.entries().iter().rev().find_map(|entry| match entry {
        AgentThreadEntry::AssistantMessage(message) => {
            let text = message.to_markdown(cx);
            let line = text
                .lines()
                .map(|line| line.trim().trim_start_matches(['#', '-', '*', ' ']))
                .find(|line| !line.is_empty())?
                .to_string();
            Some(if line.chars().count() > SUMMARY_CHARS {
                let cut: String = line.chars().take(SUMMARY_CHARS).collect();
                format!("{cut}…")
            } else {
                line
            })
        }
        _ => None,
    })
}

async fn wait_for_root_thread(
    panel: &Entity<AgentPanel>,
    thread_id: ThreadId,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<AcpThread>> {
    let attempts = THREAD_READY_TIMEOUT.as_millis() / THREAD_READY_POLL.as_millis();
    for _ in 0..attempts {
        let thread = cx.update(|_, cx| {
            panel
                .read(cx)
                .conversation_view_for_id(&thread_id, cx)
                .and_then(|view| view.read(cx).root_thread(cx))
        })?;
        if let Some(thread) = thread {
            return Ok(thread);
        }
        cx.background_executor().timer(THREAD_READY_POLL).await;
    }
    Err(anyhow!(
        "the routine's thread did not connect in {} s",
        THREAD_READY_TIMEOUT.as_secs()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use task_agents::parse_task_agent;

    fn agent(frontmatter: &str) -> TaskAgent {
        parse_task_agent(
            Path::new("/app/.asylum/agents/revisar.md"),
            &format!("---\nname: Revisor\n{frontmatter}---\nRevisa."),
            TaskAgentSource::Project {
                worktree_root_name: "app".into(),
            },
        )
        .expect("agent should parse")
    }

    #[test]
    fn test_routine_agent_always_asks_before_leaving_the_app() {
        let routine = routine_agent(
            agent("permissions:\n  repo_pr_comment: allow\n  repo_create_pr: deny\n"),
            true,
        );
        let mode = |tool: &str| {
            routine
                .permissions
                .get(tool)
                .and_then(|rules| rules.default)
        };
        assert_eq!(mode("repo_pr_comment"), Some(PermissionMode::Confirm));
        assert_eq!(mode("repo_pr_line_comment"), Some(PermissionMode::Confirm));
        // A tool the agent never may use stays off.
        assert_eq!(mode("repo_create_pr"), Some(PermissionMode::Deny));
        assert_eq!(mode("clickup_set_status"), Some(PermissionMode::Confirm));
        let terminal = routine
            .permissions
            .get(agent::TerminalTool::NAME)
            .expect("terminal rules");
        assert!(
            terminal
                .confirm
                .iter()
                .any(|pattern| pattern.contains("push"))
        );
        assert!(routine.tools.is_empty());
    }

    #[test]
    fn test_read_only_routine_cannot_write() {
        let routine = routine_agent(agent("limits:\n  where: read_only\n"), false);
        assert_eq!(routine.tools.get(agent::EditFileTool::NAME), Some(&false));
        assert_eq!(routine.tools.get(agent::WriteFileTool::NAME), Some(&false));
    }

    #[test]
    fn test_routine_worktree_is_found_above_the_root() {
        assert!(is_routine_worktree_path(Path::new(
            "/Users/me/.asylum/worktrees/app/rotina-revisor-20261217-0900/app"
        )));
        assert!(!is_routine_worktree_path(Path::new(
            "/Users/me/Projects/app"
        )));
    }

    #[test]
    fn test_slot_key_is_shared_by_windows_of_a_project() {
        let revisar = agent("");
        assert_eq!(
            slot_key(&revisar, "0 9 * * *@2026-12-17T09:00"),
            "app/revisor/0 9 * * *@2026-12-17T09:00"
        );
    }

    #[test]
    fn test_routine_prompt_names_the_worktree() {
        let revisar = agent("");
        let text = routine_prompt(
            &revisar,
            "Revise os PRs",
            &RunTrigger::Manual,
            Some(&PathBuf::from("/tmp/rotina-revisar")),
        );
        assert!(text.contains("/tmp/rotina-revisar"));
        assert!(text.ends_with("Revise os PRs"));
    }
}
