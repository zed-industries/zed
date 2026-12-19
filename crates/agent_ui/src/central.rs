//! The Central: a window's agents, the requests that wait for you, its routines and its
//! projects, beside an island with the page picked in its sidebar.

use crate::routines_view::{
    self, RoutinesView, approve_label, describe_event, describe_today, estimated_progress,
    format_tokens, open_run_thread, render_requests_column, render_running_card,
    render_waiting_card, run_agent_now, run_subject, set_paused_all,
};
use crate::task_agents_view::{AgentSettingsTab, TaskAgentsView, start_agent_thread};
use crate::thread_metadata_store::ThreadMetadata;
use crate::threads_archive_view::{ThreadsArchiveView, ThreadsArchiveViewEvent};
use crate::{Agent, AgentPanel, AgentThreadSource};
use agent_routines::{RoutineRun, RoutineStore, RunStatus, RunTrigger, UpcomingRun};
use anyhow::{Context as _, Result};
use chrono::{Datelike as _, Local, NaiveDate, NaiveDateTime, Timelike as _, Utc};
use editor::{Editor, EditorEvent};
use gpui::{
    Action, AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, IntoElement,
    ParentElement, Render, SharedString, Styled, Subscription, Task, WeakEntity, Window, px,
};
use i18n::t;
use project::ProjectGroupKey;
use settings_ui::SettingsProfiles;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;
use task_agents::{CronSchedule, RoutineWorkspace, TaskAgent, load_task_agents};
use ui::{
    ContextMenu, EmptyState, GroupedRow, KeyBinding, NavItem, PlatformButtonKind, PopoverMenu,
    PopoverMenuHandle, PopoverTriggerArea, StatusTone, Tooltip, agent_avatar, agent_state_pill,
    card, composer_surface, error_callout, info_note, page_tab, pill_button, platform_button,
    platform_group, prelude::*, progress_line, round_icon_button, section_header, text_field,
};
use util::ResultExt as _;
use workspace::{
    CloseWindow, MultiWorkspace, OpenMode, OpenOptions, RecentWorkspace,
    SerializedWorkspaceLocation, Workspace, WorkspaceDb, WorkspaceMode, render_mode_switch,
    workspace_card_gap,
};
use zed_actions::command_palette;

const SIDEBAR_WIDTH: f32 = 248.;
const RECENT_PROJECTS_SHOWN: usize = 6;
const UPCOMING_SHOWN: usize = 5;
const SIDE_COLUMN_WIDTH: f32 = 380.;
const WEEK_DAYS: i64 = 7;
/// How long a project opened from the composer gets to load its Agent panel.
const PANEL_WAIT_ATTEMPTS: usize = 40;
const PANEL_WAIT_INTERVAL: Duration = Duration::from_millis(250);

type WorkspaceAction =
    Box<dyn FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) -> Result<()>>;

pub fn init(cx: &mut App) {
    workspace::register_central_view(cx, |workspace, window, cx| {
        let view = cx.new(|cx| CentralView::new(workspace, window, cx));
        let focus_handle = view.focus_handle(cx);
        (view.into(), focus_handle)
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CentralPage {
    Today,
    NeedsYou,
    Agents,
    Routines,
    Threads,
    Agent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentTab {
    Activity,
    Instructions,
    When,
    Tools,
    Limits,
}

impl AgentTab {
    fn settings(self) -> Option<AgentSettingsTab> {
        match self {
            Self::Activity => None,
            Self::Instructions => Some(AgentSettingsTab::Instructions),
            Self::When => Some(AgentSettingsTab::When),
            Self::Tools => Some(AgentSettingsTab::Tools),
            Self::Limits => Some(AgentSettingsTab::Limits),
        }
    }
}

pub struct CentralView {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    page: CentralPage,
    agents: Vec<TaskAgent>,
    agents_loaded: bool,
    recent_projects: Vec<RecentWorkspace>,
    task_agents_view: Option<Entity<TaskAgentsView>>,
    routines_view: Option<Entity<RoutinesView>>,
    threads_view: Option<Entity<ThreadsArchiveView>>,
    composer: Entity<Editor>,
    /// The agent picked in the composer's chip; an `@name` at the start of the text wins.
    composer_agent: Option<String>,
    /// Where the composer's thread opens; `None` is this window's project.
    composer_project: Option<(ProjectGroupKey, SharedString)>,
    agent_menu_handle: PopoverMenuHandle<ContextMenu>,
    /// Why the last thread the Central tried to start didn't open.
    thread_error: Option<SharedString>,
    selected_agent: Option<String>,
    agent_tab: AgentTab,
    agent_settings_view: Option<Entity<TaskAgentsView>>,
    _load_agents_task: Task<()>,
    _load_projects_task: Task<()>,
    _clock: Task<()>,
    _threads_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl CentralView {
    fn new(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(&t!("agent_ui.central.composer.placeholder"), window, cx);
            editor
        });
        let composer_focus = composer.focus_handle(cx);
        let mut subscriptions = vec![
            cx.observe_global::<task_agents::TaskAgentsRevision>(|this, cx| this.reload_agents(cx)),
            cx.subscribe_in(
                &composer,
                window,
                |this, _, event: &EditorEvent, window, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        this.composer_edited(window, cx);
                    }
                },
            ),
            cx.on_focus(&composer_focus, window, |_, _, cx| cx.notify()),
            cx.on_blur(&composer_focus, window, |_, _, cx| cx.notify()),
        ];
        if let Some(store) = RoutineStore::global(cx) {
            subscriptions.push(cx.observe(&store, |_, _, cx| cx.notify()));
        }
        // Built while the workspace is being updated, so whatever reads it waits a turn.
        let load_task = cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| {
                this.reload_agents(cx);
                this.reload_recent_projects(cx);
            })
            .log_err();
        });
        // The greeting, the date and the progress of running runs move with the clock.
        let clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(30))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            workspace,
            focus_handle: cx.focus_handle(),
            page: CentralPage::Today,
            agents: Vec::new(),
            agents_loaded: false,
            recent_projects: Vec::new(),
            task_agents_view: None,
            routines_view: None,
            threads_view: None,
            composer,
            composer_agent: None,
            composer_project: None,
            agent_menu_handle: PopoverMenuHandle::default(),
            thread_error: None,
            selected_agent: None,
            agent_tab: AgentTab::Activity,
            agent_settings_view: None,
            _load_agents_task: load_task,
            _load_projects_task: Task::ready(()),
            _clock: clock,
            _threads_subscription: None,
            _subscriptions: subscriptions,
        }
    }

    fn reload_agents(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let roots = routines_view::worktree_roots(&project, cx);
        let fs = project.read(cx).fs().clone();
        self._load_agents_task = cx.spawn(async move |this, cx| {
            let (agents, errors) = load_task_agents(fs, roots).await;
            for error in errors {
                log::warn!(
                    "central: skipped {}: {}",
                    error.path.display(),
                    error.message
                );
            }
            this.update(cx, |this, cx| {
                this.agents = agents.into_iter().filter(|agent| agent.enabled).collect();
                this.agents_loaded = true;
                cx.notify();
            })
            .log_err();
        });
    }

    fn reload_recent_projects(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let fs = workspace.read(cx).app_state().fs.clone();
        let db = WorkspaceDb::global(cx);
        self._load_projects_task = cx.spawn(async move |this, cx| {
            let recent_projects = match db.recent_project_workspaces(fs.as_ref()).await {
                Ok(recent_projects) => recent_projects,
                Err(error) => {
                    log::error!("central: could not read the recent projects: {error:#}");
                    return;
                }
            };
            this.update(cx, |this, cx| {
                // Remote projects need the connection modal of `recent_projects`.
                this.recent_projects = recent_projects
                    .into_iter()
                    .filter(|recent| matches!(recent.location, SerializedWorkspaceLocation::Local))
                    .take(RECENT_PROJECTS_SHOWN)
                    .collect();
                cx.notify();
            })
            .log_err();
        });
    }

    fn set_page(&mut self, page: CentralPage, window: &mut Window, cx: &mut Context<Self>) {
        self.page = page;
        match page {
            CentralPage::Agents => self.ensure_task_agents_view(window, cx),
            CentralPage::Routines => self.ensure_routines_view(cx),
            CentralPage::Threads => self.ensure_threads_view(window, cx),
            CentralPage::Today | CentralPage::NeedsYou | CentralPage::Agent => {}
        }
        cx.notify();
    }

    fn open_agent(&mut self, agent_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_agent.as_deref() != Some(agent_id.as_str()) {
            self.agent_tab = AgentTab::Activity;
        }
        self.selected_agent = Some(agent_id);
        self.thread_error = None;
        self.set_page(CentralPage::Agent, window, cx);
        self.set_agent_tab(self.agent_tab, window, cx);
    }

    fn set_agent_tab(&mut self, tab: AgentTab, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_tab = tab;
        if let (Some(settings_tab), Some(agent_id)) = (tab.settings(), self.selected_agent.clone())
        {
            match self.agent_settings_view.clone() {
                Some(view) => {
                    view.update(cx, |view, cx| view.show_agent(&agent_id, settings_tab, cx))
                }
                None => {
                    if let Some(workspace) = self.workspace.upgrade() {
                        let project = workspace.read(cx).project().clone();
                        let weak_workspace = self.workspace.clone();
                        self.agent_settings_view = Some(cx.new(|cx| {
                            TaskAgentsView::new_embedded(
                                project,
                                weak_workspace,
                                &agent_id,
                                settings_tab,
                                window,
                                cx,
                            )
                        }));
                    }
                }
            }
        }
        cx.notify();
    }

    fn composer_edited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.thread_error = None;
        let text = self.composer.read(cx).text(cx);
        if ends_with_lone_mention(&text) && !self.agent_menu_handle.is_deployed() {
            self.agent_menu_handle.show(window, cx);
        }
        cx.notify();
    }

    fn pick_agent(
        &mut self,
        agent_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_agent = agent_id;
        let text = self.composer.read(cx).text(cx);
        if ends_with_lone_mention(&text) {
            let trimmed = text.trim_end_matches('@').to_string();
            self.composer
                .update(cx, |editor, cx| editor.set_text(trimmed, window, cx));
        }
        window.focus(&self.composer.focus_handle(cx), cx);
        cx.notify();
    }

    fn send_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).text(cx);
        let (mention, prompt) = parse_agent_mention(&text, &self.agents);
        let agent = mention.or_else(|| {
            self.composer_agent
                .as_ref()
                .and_then(|id| self.agents.iter().find(|agent| &agent.id == id))
        });
        let command = agent.map(|agent| agent.command.clone());
        let prompt = (!prompt.is_empty()).then_some(prompt);
        if command.is_none() && prompt.is_none() {
            return;
        }
        let start: WorkspaceAction = Box::new(move |workspace, window, cx| {
            start_agent_thread(workspace, command.as_deref(), prompt.as_deref(), window, cx)
        });
        match self.composer_project.clone() {
            // The composer is cleared once the thread has started there, so a failed open
            // keeps the request.
            Some((key, _)) => self.open_project(key, Some(start), window, cx),
            None => {
                if self.start_here(start, window, cx) {
                    self.clear_composer(window, cx);
                }
            }
        }
    }

    fn clear_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |editor, cx| editor.set_text("", window, cx));
        self.composer_agent = None;
        cx.notify();
    }

    /// Runs `action` on this window's workspace once its Agent panel is there, switching to
    /// Código; otherwise says why nothing opened. Returns whether it ran.
    fn start_here(
        &mut self,
        action: WorkspaceAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let result = self
            .workspace
            .update(cx, |workspace, cx| {
                workspace
                    .panel::<AgentPanel>(cx)
                    .context("the agent panel isn't loaded in this workspace")?;
                workspace.set_mode(WorkspaceMode::Code, window, cx);
                action(workspace, window, cx)
            })
            .and_then(|result| result);
        match result {
            Ok(()) => {
                self.thread_error = None;
                true
            }
            Err(error) => {
                log::error!("central: could not start a thread: {error:#}");
                self.thread_error = Some(t!("agent_ui.central.composer.panel_unavailable"));
                cx.notify();
                false
            }
        }
    }

    fn open_agent_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.set_mode(WorkspaceMode::Code, window, cx);
                workspace
                    .open_abs_path(path, OpenOptions::default(), window, cx)
                    .detach_and_log_err(cx);
            })
            .log_err();
    }

    fn ensure_task_agents_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task_agents_view.is_some() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let weak_workspace = self.workspace.clone();
        self.task_agents_view =
            Some(cx.new(|cx| TaskAgentsView::new(project, weak_workspace, window, cx)));
    }

    fn ensure_routines_view(&mut self, cx: &mut Context<Self>) {
        if self.routines_view.is_some() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let weak_workspace = self.workspace.clone();
        self.routines_view = Some(cx.new(|cx| RoutinesView::new(project, weak_workspace, cx)));
    }

    fn ensure_threads_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.threads_view.is_some() {
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(agent_panel) = workspace.read(cx).panel::<AgentPanel>(cx) else {
            return;
        };
        let agent_server_store = workspace
            .read(cx)
            .project()
            .read(cx)
            .agent_server_store()
            .downgrade();
        let agent_connection_store = agent_panel.read(cx).connection_store().downgrade();
        let weak_workspace = self.workspace.clone();
        let threads_view = cx.new(|cx| {
            ThreadsArchiveView::new(
                weak_workspace,
                agent_connection_store,
                agent_server_store,
                window,
                cx,
            )
        });
        self._threads_subscription = Some(cx.subscribe_in(
            &threads_view,
            window,
            |this, _, event: &ThreadsArchiveViewEvent, window, cx| match event {
                ThreadsArchiveViewEvent::Close => this.set_page(CentralPage::Today, window, cx),
                ThreadsArchiveViewEvent::Activate { thread } => {
                    this.open_thread(thread, window, cx)
                }
                ThreadsArchiveViewEvent::NewThread => this.open_agent_panel(window, cx),
                ThreadsArchiveViewEvent::CancelRestore { .. } | ThreadsArchiveViewEvent::Import => {
                }
            },
        ));
        self.threads_view = Some(threads_view);
    }

    fn open_thread(&mut self, thread: &ThreadMetadata, window: &mut Window, cx: &mut App) {
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.set_mode(WorkspaceMode::Code, window, cx);
                let Some(panel) = workspace.focus_panel::<AgentPanel>(window, cx) else {
                    return;
                };
                panel.update(cx, |panel, cx| {
                    panel.load_agent_thread(
                        Agent::from(thread.agent_id.clone()),
                        thread.thread_id,
                        Some(thread.folder_paths().clone()),
                        thread.title.clone(),
                        true,
                        AgentThreadSource::AgentPanel,
                        window,
                        cx,
                    )
                });
            })
            .log_err();
    }

    fn open_agent_panel(&mut self, window: &mut Window, cx: &mut App) {
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.set_mode(WorkspaceMode::Code, window, cx);
                workspace.focus_panel::<AgentPanel>(window, cx);
            })
            .log_err();
    }

    /// Opens the project in Código, then runs `then` on its workspace once its Agent panel has
    /// loaded.
    fn open_project(
        &mut self,
        key: ProjectGroupKey,
        then: Option<WorkspaceAction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(handle) = window.window_handle().downcast::<MultiWorkspace>() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let opened = async {
                let existing = handle
                    .update(cx, |multi_workspace, _, cx| {
                        multi_workspace.last_active_workspace_for_group(&key, cx)
                    })
                    .log_err()
                    .flatten();
                let workspace = match existing {
                    Some(workspace) => {
                        handle.update(cx, |multi_workspace, window, cx| {
                            multi_workspace.activate(workspace.clone(), None, window, cx);
                        })?;
                        workspace
                    }
                    None => {
                        let path_list = key.path_list().clone();
                        let task = handle.update(cx, |multi_workspace, window, cx| {
                            multi_workspace.find_or_create_workspace(
                                path_list,
                                None,
                                Some(key.clone()),
                                |_, _, _| Task::ready(Ok(None)),
                                Some(Box::new(|workspace, window, cx| {
                                    workspace.set_mode(WorkspaceMode::Code, window, cx)
                                })),
                                OpenMode::Activate,
                                None,
                                window,
                                cx,
                            )
                        })?;
                        task.await?
                    }
                };
                if then.is_some() {
                    // A project opened just now loads its panels after the workspace exists.
                    for _ in 0..PANEL_WAIT_ATTEMPTS {
                        if workspace.read_with(cx, |workspace, cx| {
                            workspace.panel::<AgentPanel>(cx).is_some()
                        }) {
                            break;
                        }
                        cx.background_executor().timer(PANEL_WAIT_INTERVAL).await;
                    }
                }
                anyhow::Ok(workspace)
            }
            .await;
            let workspace = match opened {
                Ok(workspace) => workspace,
                Err(error) => {
                    log::error!("central: could not open the project: {error:#}");
                    this.update(cx, |this, cx| {
                        this.thread_error = Some(t!("agent_ui.central.composer.project_failed"));
                        cx.notify();
                    })
                    .log_err();
                    return;
                }
            };
            handle
                .update(cx, |_, window, cx| {
                    let started = workspace.update(cx, |workspace, cx| {
                        workspace.set_mode(WorkspaceMode::Code, window, cx);
                        let then = then?;
                        match then(workspace, window, cx) {
                            Ok(()) => Some(()),
                            Err(error) => {
                                log::error!("central: could not start a thread: {error:#}");
                                workspace.show_error(
                                    t!("agent_ui.central.composer.panel_unavailable").to_string(),
                                    cx,
                                );
                                None
                            }
                        }
                    });
                    if started.is_some() {
                        this.update(cx, |this, cx| {
                            this.thread_error = None;
                            this.clear_composer(window, cx);
                        })
                        .log_err();
                    }
                })
                .log_err();
        })
        .detach();
    }

    fn render_search(&self, cx: &App) -> impl IntoElement {
        text_field(false, cx)
            .id("central-search")
            .gap(px(8.))
            .cursor_pointer()
            .child(
                Icon::new(IconName::MagnifyingGlass)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(t!("agent_ui.central.search_placeholder"))
                        .size(LabelSize::Small)
                        .color(Color::Placeholder)
                        .truncate(),
                ),
            )
            .child(KeyBinding::for_action_in(
                &command_palette::Toggle,
                &self.focus_handle,
                cx,
            ))
            .on_click(|_, window, cx| {
                window.dispatch_action(command_palette::Toggle.boxed_clone(), cx)
            })
    }

    fn render_nav_item(
        &self,
        page: CentralPage,
        icon: IconName,
        label: SharedString,
        badge: Option<usize>,
        cx: &mut Context<Self>,
    ) -> NavItem {
        let active =
            self.page == page || (page == CentralPage::Agents && self.page == CentralPage::Agent);
        NavItem::new(
            SharedString::from(format!("central-nav-{page:?}")),
            icon,
            label,
        )
        .active(active)
        .badge(badge)
        .on_click(cx.listener(move |this, _, window, cx| this.set_page(page, window, cx)))
    }

    fn render_agents_list(
        &self,
        store: Option<&RoutineStore>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let (active_background, hover_background) =
            (colors.element_hover, colors.ghost_element_hover);
        let rows = self.agents.iter().enumerate().map(|(index, agent)| {
            let tone = store
                .map(|store| agent_state(&agent.id, store.runs(), store.is_paused(&agent.id)))
                .unwrap_or(AgentState::Free)
                .tone();
            let active = self.page == CentralPage::Agent
                && self.selected_agent.as_deref() == Some(agent.id.as_str());
            let agent_id = agent.id.clone();
            h_flex()
                .id(("central-agent", index))
                .w_full()
                .h(px(28.))
                .flex_none()
                .pl(px(30.))
                .pr(px(10.))
                .gap_2()
                .rounded(Radius::Md.rems())
                .cursor_pointer()
                .when(active, |this| this.bg(active_background))
                .when(!active, |this| this.hover(|this| this.bg(hover_background)))
                .child(agent_avatar(&agent.name, px(20.), cx))
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new(agent.name.clone())
                            .size(LabelSize::Small)
                            .weight(if active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .color(if active { Color::Default } else { Color::Muted })
                            .truncate(),
                    ),
                )
                .child(tone.dot(cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_agent(agent_id.clone(), window, cx)
                }))
                .into_any_element()
        });
        let rows: Vec<AnyElement> = rows.collect();
        v_flex()
            .w_full()
            .gap_0p5()
            .children(rows)
            .when(self.agents.is_empty(), |this| {
                this.child(sidebar_placeholder(t!("agent_ui.central.agents.empty")).pl(px(30.)))
            })
    }

    fn render_projects(&self, store: Option<&RoutineStore>, cx: &mut Context<Self>) -> Div {
        let open_project = IconButton::new("central-open-project", IconName::Plus)
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text(t!("agent_ui.central.projects.open")))
            .on_click(|_, window, cx| {
                window.dispatch_action(
                    zed_actions::OpenRecent {
                        create_new_window: Some(false),
                    }
                    .boxed_clone(),
                    cx,
                )
            })
            .into_any_element();
        let mut section =
            v_flex()
                .w_full()
                .gap_0p5()
                .child(div().px(px(10.)).child(section_header(
                    t!("agent_ui.central.projects"),
                    Some(open_project),
                )));
        if self.recent_projects.is_empty() {
            return section
                .child(sidebar_placeholder(t!("agent_ui.central.projects.empty")).px(px(10.)));
        }
        for (index, recent) in self.recent_projects.iter().enumerate() {
            let running = running_in_project(recent, store);
            let key = recent.project_group_key();
            section = section.child(
                h_flex()
                    .id(("central-project", index))
                    .w_full()
                    .h(px(30.))
                    .flex_none()
                    .px(px(10.))
                    .gap_2()
                    .rounded(Radius::Md.rems())
                    .cursor_pointer()
                    .hover(|this| this.bg(cx.theme().colors().ghost_element_hover))
                    .child(if running > 0 {
                        StatusTone::Accent.dot(cx)
                    } else {
                        StatusTone::Neutral.dot(cx)
                    })
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(project_name(recent))
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                    )
                    .when(running > 0, |this| {
                        this.child(
                            Label::new(t!("agent_ui.routines.chip.running_count", count = running))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_project(key.clone(), None, window, cx)
                    })),
            );
        }
        section
    }

    fn render_routines_card(&self, store: Option<&RoutineStore>, cx: &App) -> impl IntoElement {
        let today = Local::now().date_naive();
        let paused_all = store.and_then(|store| store.paused_all_until()).is_some();
        let active = self
            .agents
            .iter()
            .filter(|agent| agent.triggers.is_routine())
            .filter(|agent| !store.is_some_and(|store| store.is_paused(&agent.id)))
            .count();
        let tokens: u64 = store
            .map(|store| {
                self.agents
                    .iter()
                    .map(|agent| store.usage_on(&agent.id, today).1)
                    .sum()
            })
            .unwrap_or_default();
        let pause_button = if paused_all {
            IconButton::new("central-resume-all", IconName::PlayOutlined)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(t!("agent_ui.routines.resume")))
                .on_click(|_, _, cx| set_paused_all(None, cx))
        } else {
            IconButton::new("central-pause-all", IconName::DebugPause)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(t!("agent_ui.routines.pause_hour")))
                .on_click(|_, _, cx| {
                    set_paused_all(Some(chrono::Utc::now() + chrono::Duration::hours(1)), cx)
                })
        };
        card(cx)
            .p(px(12.))
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(if paused_all {
                        StatusTone::Neutral.dot(cx)
                    } else {
                        StatusTone::Success.dot(cx)
                    })
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(t!("agent_ui.central.routines_active", count = active))
                                .size(LabelSize::Small)
                                .weight(FontWeight::MEDIUM)
                                .truncate(),
                        ),
                    )
                    .child(pause_button),
            )
            .child(
                Label::new(t!(
                    "agent_ui.central.tokens_today",
                    count = format_tokens(tokens)
                ))
                .size(LabelSize::XSmall)
                .color(Color::Muted),
            )
    }

    fn render_profile(&self, cx: &App) -> impl IntoElement {
        let name: SharedString = cx
            .try_global::<SettingsProfiles>()
            .and_then(|profiles| profiles.current.as_ref())
            .map(|profile| profile.name.clone())
            .unwrap_or_else(|| paths::current_profile_id().into());
        h_flex()
            .w_full()
            .h(px(40.))
            .flex_none()
            .px(px(6.))
            .gap_2()
            .child(agent_avatar(&name, px(24.), cx))
            .child(
                div().flex_1().min_w_0().child(
                    Label::new(name.clone())
                        .size(LabelSize::Small)
                        .weight(FontWeight::MEDIUM)
                        .truncate(),
                ),
            )
            .child(
                IconButton::new("central-settings", IconName::Settings)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text(t!("agent_ui.central.settings")))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(zed_actions::OpenSettings.boxed_clone(), cx)
                    }),
            )
    }

    fn render_sidebar(
        &self,
        store: Option<&RoutineStore>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let waiting = store
            .map(|store| store.waiting_for_you().count())
            .unwrap_or_default();
        let navigation = v_flex()
            .w_full()
            .gap_0p5()
            .child(self.render_nav_item(
                CentralPage::Today,
                IconName::Sun,
                t!("agent_ui.central.nav.today"),
                None,
                cx,
            ))
            .child(self.render_nav_item(
                CentralPage::NeedsYou,
                IconName::Inbox,
                t!("agent_ui.central.nav.needs_you"),
                (waiting > 0).then_some(waiting),
                cx,
            ))
            .child(self.render_nav_item(
                CentralPage::Agents,
                IconName::Bot,
                t!("agent_ui.central.nav.agents"),
                None,
                cx,
            ))
            .when(
                matches!(self.page, CentralPage::Agents | CentralPage::Agent),
                |this| this.child(self.render_agents_list(store, cx)),
            )
            .child(self.render_nav_item(
                CentralPage::Routines,
                IconName::Clock,
                t!("agent_ui.central.nav.routines"),
                None,
                cx,
            ))
            .child(self.render_nav_item(
                CentralPage::Threads,
                IconName::Chat,
                t!("agent_ui.central.nav.threads"),
                None,
                cx,
            ));
        v_flex()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .px_2()
            .pb_2()
            .gap_3()
            .children(platform_title_bar::render_panel_window_controls_row(
                true,
                Box::new(CloseWindow),
                window,
                cx,
            ))
            .child(render_mode_switch(WorkspaceMode::Central, &self.focus_handle, cx).w_full())
            .child(self.render_search(cx))
            .child(
                v_flex()
                    .id("central-navigation")
                    .flex_1()
                    .min_h_0()
                    .gap_4()
                    .overflow_y_scroll()
                    .child(navigation)
                    .child(self.render_projects(store, cx)),
            )
            .child(self.render_routines_card(store, cx))
            .child(self.render_profile(cx))
    }

    fn open_new_routine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agents.is_empty() {
            self.set_page(CentralPage::Agents, window, cx);
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let fs = workspace.read(cx).project().read(cx).fs().clone();
        routines_view::open_schedule_modal(&self.workspace, fs, &self.agents, None, window, cx);
    }

    fn render_today(
        &self,
        store: Option<&RoutineStore>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.agents_loaded && self.agents.is_empty() {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div().max_w(px(460.)).child(
                        EmptyState::new(
                            IconName::Bot,
                            t!("agent_ui.central.today.no_agents.title"),
                        )
                        .description(t!("agent_ui.central.today.no_agents.description"))
                        .action(
                            platform_button(
                                "central-today-create-agent",
                                PlatformButtonKind::Primary,
                                Some(IconName::Plus),
                                t!("agent_ui.central.today.no_agents.action"),
                                cx,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.set_page(CentralPage::Agents, window, cx)
                                },
                            )),
                        ),
                    ),
                )
                .into_any_element();
        }
        let now = Local::now().naive_local();
        let runs = store.map(|store| store.runs()).unwrap_or_default();
        let overview = TodayOverview::new(runs, now.date());
        v_flex()
            .id("central-today")
            .size_full()
            .overflow_y_scroll()
            .p(px(40.))
            .gap(px(28.))
            .child(self.render_today_header(store, &overview, now, cx))
            .child(self.render_composer(window, cx))
            .children(self.render_today_notes(store, now.date(), cx))
            .child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap(px(40.))
                    .child(self.render_today_main(&overview, runs, cx))
                    .child(self.render_today_side(store, now, cx)),
            )
            .into_any_element()
    }

    fn render_today_header(
        &self,
        store: Option<&RoutineStore>,
        overview: &TodayOverview,
        now: NaiveDateTime,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title = match overview.waiting.len() {
            0 => t!("agent_ui.central.today.all_clear").to_string(),
            count => {
                let waiting = if count == 1 {
                    t!("agent_ui.central.today.waiting.one")
                } else {
                    t!("agent_ui.central.today.waiting.other", count = count)
                };
                format!("{} {waiting}", Greeting::for_hour(now.hour()).label())
            }
        };
        let summary = match (overview.runs_today, overview.first_start) {
            (1, Some(start)) => t!(
                "agent_ui.central.today.summary.one",
                time = start.format("%-H:%M")
            ),
            (count, Some(start)) if count > 1 => t!(
                "agent_ui.central.today.summary.other",
                count = count,
                time = start.format("%-H:%M")
            ),
            _ => t!("agent_ui.central.today.summary.none"),
        };
        let pause_button = if store.and_then(|store| store.paused_all_until()).is_some() {
            platform_button(
                "central-today-resume",
                PlatformButtonKind::Ghost,
                None,
                t!("agent_ui.routines.resume"),
                cx,
            )
            .on_click(|_, _, cx| set_paused_all(None, cx))
        } else {
            platform_button(
                "central-today-pause",
                PlatformButtonKind::Ghost,
                None,
                t!("agent_ui.central.today.pause_all"),
                cx,
            )
            .on_click(|_, _, cx| set_paused_all(Some(Utc::now() + chrono::Duration::hours(1)), cx))
        };
        h_flex()
            .w_full()
            .items_end()
            .gap_4()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        Label::new(describe_today(now))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Label::new(title)
                            .size(LabelSize::Custom(rems_from_px(26_f32)))
                            .weight(FontWeight::BOLD),
                    )
                    .child(
                        Label::new(summary)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(
                h_flex().flex_none().gap_2().child(pause_button).child(
                    platform_button(
                        "central-today-new-routine",
                        PlatformButtonKind::Secondary,
                        None,
                        t!("agent_ui.routines.new"),
                        cx,
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.open_new_routine(window, cx))),
                ),
            )
    }

    fn render_today_notes(
        &self,
        store: Option<&RoutineStore>,
        today: NaiveDate,
        cx: &App,
    ) -> Vec<AnyElement> {
        let mut notes = Vec::new();
        if let Some(until) = store.and_then(|store| store.paused_all_until()) {
            notes.push(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(div().flex_1().child(info_note(
                        t!(
                            "agent_ui.routines.paused_until",
                            time = until.with_timezone(&Local).format("%H:%M")
                        ),
                        cx,
                    )))
                    .child(
                        platform_button(
                            "central-today-note-resume",
                            PlatformButtonKind::Ghost,
                            Some(IconName::PlayOutlined),
                            t!("agent_ui.routines.resume"),
                            cx,
                        )
                        .on_click(|_, _, cx| set_paused_all(None, cx)),
                    )
                    .into_any_element(),
            );
        }
        let over_limit = agents_over_token_limit(&self.agents, |agent_id| {
            store
                .map(|store| store.usage_on(agent_id, today).1)
                .unwrap_or_default()
        });
        if !over_limit.is_empty() {
            let names = over_limit
                .iter()
                .map(|agent| agent.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let text = if over_limit.len() == 1 {
                t!("agent_ui.central.today.token_limit.one", agents = names)
            } else {
                t!("agent_ui.central.today.token_limit.other", agents = names)
            };
            notes.push(info_note(text, cx).into_any_element());
        }
        notes
    }

    fn render_today_main(
        &self,
        overview: &TodayOverview,
        runs: &[RoutineRun],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut column = v_flex().flex_1().min_w_0().max_w(px(956.)).gap(px(28.));
        if !overview.waiting.is_empty() {
            let see_all = platform_button(
                "central-today-see-all",
                PlatformButtonKind::Ghost,
                None,
                t!("agent_ui.central.today.see_all"),
                cx,
            )
            .on_click(
                cx.listener(|this, _, window, cx| this.set_page(CentralPage::NeedsYou, window, cx)),
            );
            column = column.child(
                v_flex()
                    .gap(px(12.))
                    .child(render_block_title(
                        t!("agent_ui.central.nav.needs_you"),
                        Some(overview.waiting.len().to_string().into()),
                        Some(see_all.into_any_element()),
                    ))
                    .children(
                        overview
                            .waiting
                            .iter()
                            .map(|run| render_waiting_card(run, &self.workspace, cx)),
                    ),
            );
        }
        if !overview.running.is_empty() {
            column = column.child(
                v_flex()
                    .gap(px(12.))
                    .child(render_block_title(
                        t!("agent_ui.central.today.running"),
                        Some(overview.running.len().to_string().into()),
                        None,
                    ))
                    .children(
                        overview
                            .running
                            .iter()
                            .map(|run| render_running_card(run, runs, &self.workspace, cx)),
                    ),
            );
        }
        if !overview.finished.is_empty() {
            column = column.child(
                v_flex()
                    .gap(px(4.))
                    .child(render_block_title(
                        t!("agent_ui.central.today.done"),
                        Some(overview.finished.len().to_string().into()),
                        None,
                    ))
                    .children(
                        overview
                            .finished
                            .iter()
                            .map(|run| render_finished_row(run, cx)),
                    ),
            );
        }
        if overview.waiting.is_empty()
            && overview.running.is_empty()
            && overview.finished.is_empty()
        {
            column = column.child(
                EmptyState::new(IconName::Inbox, t!("agent_ui.routines.quiet.title"))
                    .description(t!("agent_ui.routines.quiet.description")),
            );
        }
        column
    }

    fn render_today_side(
        &self,
        store: Option<&RoutineStore>,
        now: NaiveDateTime,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let team_count = match self.agents.len() {
            1 => t!("agent_ui.central.today.team_count.one"),
            count => t!("agent_ui.central.today.team_count.other", count = count),
        };
        let manage = platform_button(
            "central-today-manage",
            PlatformButtonKind::Ghost,
            None,
            t!("agent_ui.central.today.manage"),
            cx,
        )
        .on_click(
            cx.listener(|this, _, window, cx| this.set_page(CentralPage::Agents, window, cx)),
        );
        let upcoming = agent_routines::upcoming_runs(
            &self.agents,
            &BTreeSet::new(),
            now,
            now + chrono::Duration::days(7),
        );
        let mut later = v_flex().gap(px(12.)).child(render_block_title(
            t!("agent_ui.central.today.later"),
            None,
            None,
        ));
        if upcoming.is_empty() {
            later = later.child(
                Label::new(t!("agent_ui.central.today.later.empty"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            );
        }
        for upcoming_run in upcoming.iter().take(UPCOMING_SHOWN) {
            later = later.child(self.render_later_row(upcoming_run, store, now, cx));
        }
        v_flex()
            .w(px(SIDE_COLUMN_WIDTH))
            .flex_none()
            .gap(px(28.))
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(render_block_title(
                        t!("agent_ui.central.today.team"),
                        Some(team_count),
                        Some(manage.into_any_element()),
                    ))
                    .child(
                        platform_group(cx).py_1().children(
                            self.agents
                                .iter()
                                .map(|agent| render_team_row(agent, store, cx)),
                        ),
                    ),
            )
            .child(later)
    }

    fn render_later_row(
        &self,
        upcoming: &UpcomingRun,
        store: Option<&RoutineStore>,
        now: NaiveDateTime,
        cx: &App,
    ) -> impl IntoElement {
        let when = if upcoming.at.date() == now.date() {
            upcoming.at.format("%H:%M").to_string()
        } else {
            ui::utils::capitalize(&task_agents::weekday_name(upcoming.at.weekday()))
        };
        let agent = self
            .agents
            .iter()
            .find(|agent| agent.id == upcoming.agent_id);
        let title = agent
            .and_then(|agent| {
                agent
                    .triggers
                    .schedule
                    .iter()
                    .find(|schedule| schedule.cron == upcoming.cron)
            })
            .and_then(|schedule| {
                schedule
                    .prompt
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                CronSchedule::parse(&upcoming.cron)
                    .ok()
                    .and_then(|cron| cron.describe())
            })
            .unwrap_or_else(|| upcoming.cron.clone());
        let detail = if store.is_some_and(|store| store.is_paused(&upcoming.agent_id)) {
            t!("agent_ui.routines.status.paused").to_string()
        } else {
            agent
                .map(|agent| agent.description.clone())
                .unwrap_or_default()
        };
        let subtitle = if detail.is_empty() {
            upcoming.agent_name.clone()
        } else {
            format!("{} · {detail}", upcoming.agent_name)
        };
        h_flex()
            .w_full()
            .items_start()
            .gap(px(14.))
            .child(
                div().w(px(40.)).flex_none().pt_px().child(
                    Label::new(when)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted)
                        .buffer_font(cx),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        Label::new(title)
                            .size(LabelSize::Small)
                            .weight(FontWeight::MEDIUM)
                            .truncate(),
                    )
                    .child(
                        Label::new(subtitle)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
    }

    fn render_composer(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.composer.focus_handle(cx).contains_focused(window, cx);
        let weak_this = cx.entity().downgrade();
        let picked_agent = self
            .composer_agent
            .as_ref()
            .and_then(|id| self.agents.iter().find(|agent| &agent.id == id));
        let agent_label: SharedString = picked_agent
            .map(|agent| SharedString::from(agent.name.clone()))
            .unwrap_or_else(|| t!("agent_ui.central.composer.pick_agent"));
        let agent_choices: Vec<(String, String)> = self
            .agents
            .iter()
            .map(|agent| (agent.id.clone(), agent.name.clone()))
            .collect();
        let agent_menu = PopoverMenu::new("central-composer-agent-menu")
            .with_handle(self.agent_menu_handle.clone())
            .anchor(gpui::Anchor::TopRight)
            .menu({
                let weak_this = weak_this.clone();
                move |window, cx| {
                    let weak_this = weak_this.clone();
                    let agent_choices = agent_choices.clone();
                    Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                        menu = menu.entry(t!("agent_ui.central.composer.agent_any"), None, {
                            let weak_this = weak_this.clone();
                            move |window, cx| {
                                weak_this
                                    .update(cx, |this, cx| this.pick_agent(None, window, cx))
                                    .log_err();
                            }
                        });
                        for (id, name) in agent_choices {
                            let weak_this = weak_this.clone();
                            menu = menu.entry(name, None, move |window, cx| {
                                weak_this
                                    .update(cx, |this, cx| {
                                        this.pick_agent(Some(id.clone()), window, cx)
                                    })
                                    .log_err();
                            });
                        }
                        menu
                    }))
                }
            })
            .trigger(PopoverTriggerArea::new(
                pill_button(
                    "central-composer-agent",
                    Some(IconName::Bot),
                    agent_label,
                    true,
                    cx,
                )
                .tooltip(Tooltip::text(t!("agent_ui.central.composer.pick_agent"))),
            ));
        let project_label = self
            .composer_project
            .as_ref()
            .map(|(_, name)| name.clone())
            .unwrap_or_else(|| t!("agent_ui.central.composer.no_project"));
        let project_choices: Vec<(ProjectGroupKey, SharedString)> = self
            .recent_projects
            .iter()
            .map(|recent| (recent.project_group_key(), project_name(recent)))
            .collect();
        let project_menu = PopoverMenu::new("central-composer-project-menu")
            .anchor(gpui::Anchor::TopRight)
            .menu(move |window, cx| {
                let weak_this = weak_this.clone();
                let project_choices = project_choices.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    menu = menu.entry(t!("agent_ui.central.composer.no_project"), None, {
                        let weak_this = weak_this.clone();
                        move |_, cx| {
                            weak_this
                                .update(cx, |this, cx| {
                                    this.composer_project = None;
                                    cx.notify();
                                })
                                .log_err();
                        }
                    });
                    for (key, name) in project_choices {
                        let weak_this = weak_this.clone();
                        menu = menu.entry(name.clone(), None, move |_, cx| {
                            weak_this
                                .update(cx, |this, cx| {
                                    this.composer_project = Some((key.clone(), name.clone()));
                                    cx.notify();
                                })
                                .log_err();
                        });
                    }
                    menu
                }))
            })
            .trigger(PopoverTriggerArea::new(
                pill_button(
                    "central-composer-project",
                    Some(IconName::Folder),
                    project_label,
                    true,
                    cx,
                )
                .tooltip(Tooltip::text(t!("agent_ui.central.composer.pick_project"))),
            ));
        v_flex()
            .w_full()
            .gap_2()
            .child(
                composer_surface(focused, cx)
                    .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                        this.send_composer(window, cx)
                    }))
                    .child(
                        Icon::new(IconName::Sparkle)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(div().flex_1().min_w_0().child(self.composer.clone()))
                    .child(agent_menu)
                    .child(project_menu)
                    .child(
                        round_icon_button("central-composer-send", IconName::ArrowUp, cx)
                            .tooltip(Tooltip::text(t!("agent_ui.central.composer.send")))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.send_composer(window, cx)),
                            ),
                    ),
            )
            .when_some(self.thread_error.clone(), |this, error| {
                this.child(error_callout(
                    t!("agent_ui.central.composer.error"),
                    error,
                    cx,
                ))
            })
    }

    fn render_agent_page(
        &self,
        store: Option<&RoutineStore>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let agent = self
            .selected_agent
            .as_ref()
            .and_then(|id| self.agents.iter().find(|agent| &agent.id == id));
        let Some(agent) = agent else {
            if !self.agents_loaded {
                return div().into_any_element();
            }
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    EmptyState::new(IconName::Bot, t!("agent_ui.central.agent.not_found")).action(
                        platform_button(
                            "central-agent-not-found-agents",
                            PlatformButtonKind::Secondary,
                            None,
                            t!("agent_ui.central.nav.agents"),
                            cx,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_page(CentralPage::Agents, window, cx)
                        })),
                    ),
                )
                .into_any_element();
        };
        let body = match self.agent_tab {
            AgentTab::Activity => self.render_agent_activity(agent, store, cx),
            _ => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .px(px(40.))
                .py(px(24.))
                .children(self.agent_settings_view.clone())
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .w_full()
                    .flex_none()
                    .px(px(40.))
                    .pt(px(32.))
                    .gap(px(20.))
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(self.render_agent_header(agent, store, cx))
                    .children(self.thread_error.clone().map(|error| {
                        error_callout(t!("agent_ui.central.composer.error"), error, cx)
                    }))
                    .child(self.render_agent_tabs(agent, cx)),
            )
            .child(body)
            .into_any_element()
    }

    fn render_agent_header(
        &self,
        agent: &TaskAgent,
        store: Option<&RoutineStore>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let state = store
            .map(|store| agent_state(&agent.id, store.runs(), store.is_paused(&agent.id)))
            .unwrap_or(AgentState::Free);
        let paused = store.is_some_and(|store| store.paused().contains(&agent.id));
        let pause_button = {
            let agent_id = agent.id.clone();
            platform_button(
                "central-agent-pause",
                PlatformButtonKind::Ghost,
                None,
                if paused {
                    t!("agent_ui.routines.resume")
                } else {
                    t!("agent_ui.central.agent.pause")
                },
                cx,
            )
            .on_click(move |_, _, cx| {
                if let Some(store) = RoutineStore::global(cx) {
                    store.update(cx, |store, cx| store.set_paused(&agent_id, !paused, cx));
                }
            })
        };
        let chat_button = {
            let command = agent.command.clone();
            platform_button(
                "central-agent-chat",
                PlatformButtonKind::Secondary,
                None,
                t!("agent_ui.central.agent.chat"),
                cx,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                let command = command.clone();
                this.start_here(
                    Box::new(move |workspace, window, cx| {
                        start_agent_thread(workspace, Some(&command), None, window, cx)
                    }),
                    window,
                    cx,
                );
            }))
        };
        let weak_this = cx.entity().downgrade();
        let menu_agent = agent.clone();
        let workspace = self.workspace.clone();
        let more_menu = PopoverMenu::new("central-agent-more-menu")
            .anchor(gpui::Anchor::TopRight)
            .menu(move |window, cx| {
                let weak_this = weak_this.clone();
                let agent = menu_agent.clone();
                let workspace = workspace.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let file_path = agent.file_path.clone();
                    let open_file_this = weak_this.clone();
                    let edit_this = weak_this.clone();
                    menu.entry(t!("agent_ui.routines.run_now"), None, move |window, cx| {
                        run_agent_now(&workspace, &agent, window, cx)
                    })
                    .entry(
                        t!("agent_ui.central.agent.menu.open_file"),
                        None,
                        move |window, cx| {
                            open_file_this
                                .update(cx, |this, cx| {
                                    this.open_agent_file(file_path.clone(), window, cx)
                                })
                                .log_err();
                        },
                    )
                    .entry(
                        t!("agent_ui.central.agent.menu.edit"),
                        None,
                        move |window, cx| {
                            edit_this
                                .update(cx, |this, cx| {
                                    this.set_page(CentralPage::Agents, window, cx)
                                })
                                .log_err();
                        },
                    )
                }))
            })
            .trigger_with_tooltip(
                IconButton::new("central-agent-more", IconName::Ellipsis)
                    .icon_size(IconSize::Small),
                Tooltip::text(t!("agent_ui.central.agent.more")),
            );
        h_flex()
            .w_full()
            .items_start()
            .gap(px(16.))
            .child(agent_avatar(&agent.name, px(56.), cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .child(
                                Label::new(agent.name.clone())
                                    .size(LabelSize::Custom(rems_from_px(26_f32)))
                                    .weight(FontWeight::BOLD)
                                    .single_line(),
                            )
                            .child(agent_state_pill(state.label(), state.tone(), cx)),
                    )
                    .when(!agent.description.is_empty(), |this| {
                        this.child(
                            Label::new(agent.description.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .child(pause_button)
                    .child(chat_button)
                    .child(more_menu),
            )
    }

    fn render_agent_tabs(&self, agent: &TaskAgent, cx: &mut Context<Self>) -> impl IntoElement {
        let when_count = agent.triggers.schedule.len() + agent.triggers.events.len();
        let tools_count = agent.toolkits.len();
        let count = |count: usize| (count > 0).then(|| SharedString::from(count.to_string()));
        let tabs = [
            (
                AgentTab::Activity,
                t!("agent_ui.central.agent.tab.activity"),
                None,
            ),
            (
                AgentTab::Instructions,
                t!("agent_ui.central.agent.tab.instructions"),
                None,
            ),
            (
                AgentTab::When,
                t!("agent_ui.central.agent.tab.when"),
                count(when_count),
            ),
            (
                AgentTab::Tools,
                t!("agent_ui.central.agent.tab.tools"),
                count(tools_count),
            ),
            (
                AgentTab::Limits,
                t!("agent_ui.central.agent.tab.limits"),
                None,
            ),
        ];
        h_flex()
            .w_full()
            .gap(px(24.))
            .children(tabs.into_iter().map(|(tab, label, count)| {
                page_tab(
                    SharedString::from(format!("central-agent-tab-{tab:?}")),
                    label,
                    count,
                    self.agent_tab == tab,
                    cx,
                )
                .on_click(
                    cx.listener(move |this, _, window, cx| this.set_agent_tab(tab, window, cx)),
                )
            }))
    }

    fn render_agent_activity(
        &self,
        agent: &TaskAgent,
        store: Option<&RoutineStore>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let today = Local::now().date_naive();
        let runs = store.map(|store| store.runs()).unwrap_or_default();
        let activity = agent_activity(runs, &agent.id, today);
        let today_stats = agent_stats(runs, &agent.id, today, today);
        let summary = t!(
            "agent_ui.central.agent.activity.summary",
            runs = today_stats.runs,
            tokens = format_tokens(today_stats.tokens)
        );
        let mut timeline = v_flex().w_full();
        let last_index = activity.len().saturating_sub(1);
        for (index, run) in activity.iter().enumerate() {
            timeline =
                timeline.child(self.render_activity_entry(run, runs, index == last_index, cx));
        }
        if activity.is_empty() {
            timeline = timeline.child(
                EmptyState::new(
                    IconName::Sun,
                    t!("agent_ui.central.agent.activity.empty.title"),
                )
                .description(t!("agent_ui.central.agent.activity.empty.description")),
            );
        }
        let main = v_flex()
            .flex_1()
            .min_w_0()
            .max_w(px(956.))
            .gap(px(12.))
            .child(render_block_title(
                t!("agent_ui.central.agent.activity.today"),
                None,
                Some(
                    Label::new(summary)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted)
                        .into_any_element(),
                ),
            ))
            .child(timeline);
        v_flex()
            .id("central-agent-activity")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .child(
                h_flex()
                    .w_full()
                    .items_start()
                    .p(px(40.))
                    .gap(px(40.))
                    .child(main)
                    .child(self.render_agent_side(agent, store, today, cx)),
            )
            .into_any_element()
    }

    fn render_activity_entry(
        &self,
        run: &RoutineRun,
        history: &[RoutineRun],
        last: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let subject = run_subject(run);
        let title = match run.status {
            RunStatus::Running => t!("agent_ui.central.agent.activity.started", what = subject),
            RunStatus::WaitingForYou => {
                t!("agent_ui.central.agent.activity.waiting", what = subject)
            }
            RunStatus::Succeeded => t!("agent_ui.central.agent.activity.finished", what = subject),
            RunStatus::Failed | RunStatus::Interrupted if run.ended_by_user => {
                t!("agent_ui.central.agent.activity.stopped", what = subject)
            }
            RunStatus::Failed | RunStatus::Interrupted => {
                t!("agent_ui.central.agent.activity.failed", what = subject)
            }
            RunStatus::Skipped => t!("agent_ui.central.agent.activity.skipped", what = subject),
        };
        let icon = activity_icon(run);
        let detail = activity_detail(run);
        let progress = (run.status == RunStatus::Running)
            .then(|| estimated_progress(run, history, Utc::now()));
        let actions = (run.status == RunStatus::WaitingForYou).then(|| {
            let open_thread = {
                let run = run.clone();
                let workspace = self.workspace.clone();
                move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                    open_run_thread(&workspace, &run, window, cx)
                }
            };
            h_flex()
                .pt_1()
                .gap_1()
                .child(
                    platform_button(
                        SharedString::from(format!("central-activity-approve-{}", run.id)),
                        PlatformButtonKind::Primary,
                        None,
                        approve_label(run),
                        cx,
                    )
                    .on_click(open_thread.clone()),
                )
                .child(
                    platform_button(
                        SharedString::from(format!("central-activity-open-{}", run.id)),
                        PlatformButtonKind::Ghost,
                        None,
                        t!("agent_ui.central.agent.activity.open_thread"),
                        cx,
                    )
                    .on_click(open_thread),
                )
        });
        h_flex()
            .w_full()
            .items_stretch()
            .gap(px(16.))
            .child(
                v_flex()
                    .w(px(30.))
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .child(
                        h_flex()
                            .size(px(30.))
                            .flex_none()
                            .justify_center()
                            .rounded_full()
                            .bg(colors.element_hover)
                            .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted)),
                    )
                    .when(!last, |this| {
                        this.child(div().w_px().flex_1().bg(colors.border_variant))
                    }),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .pt(px(5.))
                    .pb(px(24.))
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Label::new(title)
                                        .size(LabelSize::Small)
                                        .weight(FontWeight::SEMIBOLD)
                                        .truncate(),
                                ),
                            )
                            .child(
                                Label::new(run.local_start().format("%-H:%M").to_string())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .single_line(),
                            ),
                    )
                    .when_some(detail, |this, detail| {
                        this.child(
                            Label::new(detail)
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when_some(progress, |this, progress| {
                        this.child(div().w(px(320.)).pt_1().child(progress_line(progress, cx)))
                    })
                    .children(actions),
            )
    }

    fn render_agent_side(
        &self,
        agent: &TaskAgent,
        store: Option<&RoutineStore>,
        today: NaiveDate,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let runs = store.map(|store| store.runs()).unwrap_or_default();
        let model = agent
            .model
            .as_deref()
            .map(short_model_name)
            .unwrap_or_else(|| t!("agent_ui.central.today.default_model").to_string());
        let model_block = v_flex()
            .gap(px(12.))
            .child(render_block_title(
                t!("agent_ui.central.agent.model"),
                None,
                None,
            ))
            .child(
                platform_group(cx).child(
                    GroupedRow::new(
                        "central-agent-model",
                        IconName::Sparkle,
                        t!("agent_ui.central.agent.model.main"),
                    )
                    .value(model)
                    .on_click(open_agent_tab(AgentTab::Limits, cx)),
                ),
            );

        let mut queue: Vec<&RoutineRun> = runs
            .iter()
            .filter(|run| {
                run.agent_id == agent.id
                    && matches!(run.status, RunStatus::WaitingForYou | RunStatus::Running)
            })
            .collect();
        queue.sort_by_key(|run| run.started_at);
        let queue_count = (!queue.is_empty()).then(|| {
            Label::new(t!(
                "agent_ui.central.agent.queue.count",
                count = queue.len()
            ))
            .size(LabelSize::XSmall)
            .color(Color::Muted)
            .into_any_element()
        });
        let queue_list = if queue.is_empty() {
            Label::new(t!("agent_ui.central.agent.queue.empty"))
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element()
        } else {
            platform_group(cx)
                .children(queue.iter().enumerate().map(|(index, run)| {
                    let icon = if run.status == RunStatus::WaitingForYou {
                        IconName::UserArrowUp
                    } else {
                        IconName::PlayFilled
                    };
                    let run_to_open = (*run).clone();
                    let workspace = self.workspace.clone();
                    GroupedRow::new(
                        SharedString::from(format!("central-agent-queue-{}", run.id)),
                        icon,
                        run_subject(run),
                    )
                    .value(run.local_start().format("%-H:%M").to_string())
                    .divider(index > 0)
                    .on_click(move |_, window, cx| {
                        open_run_thread(&workspace, &run_to_open, window, cx)
                    })
                }))
                .into_any_element()
        };
        let queue_block = v_flex()
            .gap(px(12.))
            .child(render_block_title(
                t!("agent_ui.central.agent.queue"),
                None,
                queue_count,
            ))
            .child(queue_list);

        let schedule_text = join_or_none(agent.triggers.schedule.iter().map(|schedule| {
            CronSchedule::parse(&schedule.cron)
                .ok()
                .and_then(|cron| cron.describe())
                .unwrap_or_else(|| schedule.cron.clone())
        }));
        let event_text = join_or_none(
            agent
                .triggers
                .events
                .iter()
                .map(|event| describe_event(event.on).to_string()),
        );
        let where_text = match agent.limits.workspace {
            RoutineWorkspace::Worktree => t!("agent_ui.task_agents.limits.worktree"),
            RoutineWorkspace::ReadOnly => t!("agent_ui.task_agents.limits.read_only"),
        };
        let when_block = v_flex()
            .gap(px(12.))
            .child(render_block_title(
                t!("agent_ui.central.agent.when"),
                None,
                None,
            ))
            .child(
                platform_group(cx)
                    .child(
                        GroupedRow::new(
                            "central-agent-schedule",
                            IconName::Clock,
                            t!("agent_ui.central.agent.when.schedule"),
                        )
                        .value(schedule_text)
                        .on_click(open_agent_tab(AgentTab::When, cx)),
                    )
                    .child(
                        GroupedRow::new(
                            "central-agent-event",
                            IconName::GitBranch,
                            t!("agent_ui.central.agent.when.event"),
                        )
                        .value(event_text)
                        .divider(true)
                        .on_click(open_agent_tab(AgentTab::When, cx)),
                    )
                    .child(
                        GroupedRow::new(
                            "central-agent-where",
                            IconName::Folder,
                            t!("agent_ui.central.agent.when.where"),
                        )
                        .value(where_text)
                        .divider(true)
                        .on_click(open_agent_tab(AgentTab::Limits, cx)),
                    ),
            );

        let week_start = today - chrono::Duration::days(WEEK_DAYS - 1);
        let week = agent_stats(runs, &agent.id, week_start, today);
        let week_block = v_flex()
            .gap(px(12.))
            .child(render_block_title(
                t!("agent_ui.central.agent.week"),
                None,
                None,
            ))
            .child(
                h_flex()
                    .w_full()
                    .child(render_week_stat(
                        week.runs.to_string(),
                        t!("agent_ui.central.agent.week.runs"),
                    ))
                    .child(render_week_stat(
                        week.done.to_string(),
                        t!("agent_ui.central.agent.week.done"),
                    ))
                    .child(render_week_stat(
                        format_tokens(week.tokens),
                        t!("agent_ui.central.agent.week.tokens"),
                    )),
            );

        v_flex()
            .w(px(SIDE_COLUMN_WIDTH))
            .flex_none()
            .gap(px(28.))
            .child(model_block)
            .child(queue_block)
            .child(when_block)
            .child(week_block)
    }

    fn render_needs_you(&self, store: Option<&RoutineStore>, cx: &App) -> AnyElement {
        v_flex()
            .id("central-needs-you")
            .size_full()
            .p_5()
            .gap_4()
            .overflow_y_scroll()
            .child(self.render_requests(store, cx))
            .into_any_element()
    }

    fn render_requests(&self, store: Option<&RoutineStore>, cx: &App) -> Div {
        let waiting: Vec<&RoutineRun> = store
            .map(|store| store.waiting_for_you().collect())
            .unwrap_or_default();
        render_requests_column(
            &waiting,
            &[],
            store.map(|store| store.runs()).unwrap_or_default(),
            &self.workspace,
            v_flex().w_full().max_w(px(720.)).gap_2p5(),
            cx,
        )
    }

    fn render_page(
        &self,
        store: Option<&RoutineStore>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.page {
            CentralPage::Today => self.render_today(store, window, cx),
            CentralPage::Agent => self.render_agent_page(store, cx),
            CentralPage::NeedsYou => self.render_needs_you(store, cx),
            CentralPage::Agents => self
                .task_agents_view
                .clone()
                .map(IntoElement::into_any_element)
                .unwrap_or_else(|| div().into_any_element()),
            CentralPage::Routines => self
                .routines_view
                .clone()
                .map(IntoElement::into_any_element)
                .unwrap_or_else(|| div().into_any_element()),
            CentralPage::Threads => match self.threads_view.clone() {
                Some(threads_view) => threads_view.into_any_element(),
                None => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(EmptyState::new(
                        IconName::Chat,
                        t!("agent_ui.central.threads.unavailable"),
                    ))
                    .into_any_element(),
            },
        }
    }
}

impl Render for CentralView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = RoutineStore::global(cx).map(|store| store.read(cx).clone());
        let background = cx.theme().colors().background;
        let island_background = cx.theme().colors().editor_background;
        let gap = workspace_card_gap(cx);
        h_flex()
            .key_context("CentralView")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(background)
            .child(self.render_sidebar(store.as_ref(), window, cx))
            .child(
                div().flex_1().min_w_0().h_full().py(gap).pr(gap).child(
                    div()
                        .size_full()
                        .workspace_card(cx)
                        .bg(island_background)
                        .child(self.render_page(store.as_ref(), window, cx)),
                ),
            )
    }
}

impl Focusable for CentralView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn running_in_project(recent: &RecentWorkspace, store: Option<&RoutineStore>) -> usize {
    let Some(store) = store else {
        return 0;
    };
    store
        .running()
        .filter(|run| {
            run.worktree.as_ref().is_some_and(|worktree| {
                recent
                    .paths
                    .paths()
                    .iter()
                    .any(|path| worktree.starts_with(path))
            })
        })
        .count()
}

fn project_name(recent: &RecentWorkspace) -> SharedString {
    recent
        .identity_paths
        .ordered_paths()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(", ")
        .into()
}

fn sidebar_placeholder(text: SharedString) -> Div {
    div().h(px(28.)).flex().items_center().child(
        Label::new(text)
            .size(LabelSize::Small)
            .color(Color::Placeholder),
    )
}

fn render_block_title(
    title: SharedString,
    count: Option<SharedString>,
    action: Option<AnyElement>,
) -> Div {
    h_flex()
        .w_full()
        .h(px(32.))
        .gap_2()
        .child(
            Label::new(title)
                .size(LabelSize::Custom(rems_from_px(14_f32)))
                .weight(FontWeight::BOLD),
        )
        .children(count.map(|count| Label::new(count).size(LabelSize::Small).color(Color::Muted)))
        .child(div().flex_1())
        .children(action)
}

fn render_team_row(agent: &TaskAgent, store: Option<&RoutineStore>, cx: &App) -> AnyElement {
    let state = store
        .map(|store| agent_state(&agent.id, store.runs(), store.is_paused(&agent.id)))
        .unwrap_or(AgentState::Free);
    let model = agent
        .model
        .as_deref()
        .map(short_model_name)
        .unwrap_or_else(|| t!("agent_ui.central.today.default_model").to_string());
    let subtitle = if agent.description.is_empty() {
        model
    } else {
        format!("{} · {model}", agent.description)
    };
    h_flex()
        .w_full()
        .px(px(14.))
        .py(px(10.))
        .gap(px(12.))
        .child(agent_avatar(&agent.name, px(28.), cx))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    Label::new(agent.name.clone())
                        .size(LabelSize::Small)
                        .weight(FontWeight::BOLD)
                        .truncate(),
                )
                .child(
                    Label::new(subtitle)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted)
                        .truncate(),
                ),
        )
        .child(agent_state_pill(state.label(), state.tone(), cx))
        .into_any_element()
}

fn render_finished_row(run: &RoutineRun, cx: &App) -> AnyElement {
    let text = run
        .summary
        .clone()
        .unwrap_or_else(|| routines_view::describe_trigger(&run.trigger).to_string());
    let finished = run
        .finished_at
        .unwrap_or(run.started_at)
        .with_timezone(&Local);
    h_flex()
        .w_full()
        .h(px(40.))
        .px_1()
        .gap(px(14.))
        .child(
            h_flex()
                .size(px(22.))
                .flex_none()
                .justify_center()
                .rounded_full()
                .bg(cx.theme().colors().element_hover)
                .child(Icon::new(IconName::Check).size(IconSize::XSmall)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Label::new(text).size(LabelSize::Small).truncate()),
        )
        .child(
            Label::new(format!(
                "{} · {}",
                run.agent_name,
                finished.format("%-H:%M")
            ))
            .size(LabelSize::XSmall)
            .color(Color::Muted)
            .single_line(),
        )
        .into_any_element()
}

fn open_agent_tab(
    tab: AgentTab,
    cx: &mut Context<CentralView>,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static {
    cx.listener(move |this, _, window, cx| this.set_agent_tab(tab, window, cx))
}

fn render_week_stat(value: String, caption: SharedString) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(
            Label::new(value)
                .size(LabelSize::Custom(rems_from_px(22_f32)))
                .weight(FontWeight::BOLD)
                .single_line(),
        )
        .child(
            Label::new(caption)
                .size(LabelSize::XSmall)
                .color(Color::Muted),
        )
}

fn short_model_name(model: &str) -> String {
    model.rsplit('/').next().unwrap_or(model).to_string()
}

fn join_or_none(parts: impl Iterator<Item = String>) -> SharedString {
    let parts: Vec<String> = parts.collect();
    if parts.is_empty() {
        t!("agent_ui.central.agent.when.none")
    } else {
        parts.join(" · ").into()
    }
}

fn activity_icon(run: &RoutineRun) -> IconName {
    if run.ended_by_user {
        return IconName::Stop;
    }
    match run.status {
        RunStatus::Running => IconName::PlayFilled,
        RunStatus::WaitingForYou => IconName::UserArrowUp,
        RunStatus::Succeeded => IconName::Check,
        RunStatus::Failed | RunStatus::Interrupted => IconName::Close,
        RunStatus::Skipped => match run.trigger {
            RunTrigger::Agent { .. } => IconName::Chat,
            RunTrigger::Event { .. } => IconName::GitBranch,
            RunTrigger::Schedule { .. } | RunTrigger::Missed { .. } => IconName::Clock,
            RunTrigger::Manual => IconName::PlayFilled,
        },
    }
}

/// The line under an activity entry: what the run asks or why it failed, else what started it
/// when the title doesn't already say so.
fn activity_detail(run: &RoutineRun) -> Option<String> {
    let detail = match run.status {
        RunStatus::WaitingForYou => run.pending.as_ref().map(|pending| pending.detail.clone()),
        RunStatus::Failed | RunStatus::Interrupted | RunStatus::Skipped => run.error.clone(),
        RunStatus::Running | RunStatus::Succeeded => None,
    }
    .filter(|detail| !detail.is_empty());
    detail.or_else(|| {
        let trigger = routines_view::describe_trigger(&run.trigger).to_string();
        (run_subject(run) != trigger).then(|| ui::utils::capitalize(&trigger))
    })
}

fn ends_with_lone_mention(text: &str) -> bool {
    let Some(before) = text.strip_suffix('@') else {
        return false;
    };
    before.chars().last().is_none_or(char::is_whitespace)
}

/// Splits a leading `@agent` off the composer's text, matching the agent's command, name or
/// file name without regard to case. An unknown `@word` stays part of the request.
fn parse_agent_mention<'a>(text: &str, agents: &'a [TaskAgent]) -> (Option<&'a TaskAgent>, String) {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix('@') else {
        return (None, trimmed.to_string());
    };
    let (token, prompt) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let token = token.to_lowercase();
    let agent = agents.iter().find(|agent| {
        [&agent.command, &agent.name, &agent.id]
            .into_iter()
            .any(|name| name.to_lowercase() == token)
    });
    match agent {
        Some(agent) => (Some(agent), prompt.trim().to_string()),
        None => (None, trimmed.to_string()),
    }
}

fn agent_activity<'a>(
    runs: &'a [RoutineRun],
    agent_id: &str,
    today: NaiveDate,
) -> Vec<&'a RoutineRun> {
    let mut activity: Vec<&RoutineRun> = runs
        .iter()
        .filter(|run| run.agent_id == agent_id && run.local_start().date() == today)
        .collect();
    activity.sort_by_key(|run| std::cmp::Reverse(run.started_at));
    activity
}

#[derive(Debug, Default, PartialEq, Eq)]
struct AgentStats {
    runs: usize,
    /// Runs that succeeded; the store keeps no record of what you approved.
    done: usize,
    tokens: u64,
}

/// What the agent did between `from` and `until`, both local days included. Skipped runs
/// didn't run, so they don't count.
fn agent_stats(
    runs: &[RoutineRun],
    agent_id: &str,
    from: NaiveDate,
    until: NaiveDate,
) -> AgentStats {
    runs.iter()
        .filter(|run| {
            let day = run.local_start().date();
            run.agent_id == agent_id
                && run.status != RunStatus::Skipped
                && day >= from
                && day <= until
        })
        .fold(AgentStats::default(), |mut stats, run| {
            stats.runs += 1;
            stats.tokens += run.tokens;
            if run.status == RunStatus::Succeeded {
                stats.done += 1;
            }
            stats
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Greeting {
    Morning,
    Afternoon,
    Evening,
}

impl Greeting {
    fn for_hour(hour: u32) -> Self {
        match hour {
            5..=11 => Self::Morning,
            12..=17 => Self::Afternoon,
            _ => Self::Evening,
        }
    }

    fn label(self) -> SharedString {
        match self {
            Self::Morning => t!("agent_ui.central.today.greeting.morning"),
            Self::Afternoon => t!("agent_ui.central.today.greeting.afternoon"),
            Self::Evening => t!("agent_ui.central.today.greeting.evening"),
        }
    }
}

struct TodayOverview<'a> {
    /// Oldest first, from any day: a request doesn't expire at midnight.
    waiting: Vec<&'a RoutineRun>,
    running: Vec<&'a RoutineRun>,
    finished: Vec<&'a RoutineRun>,
    runs_today: usize,
    first_start: Option<NaiveDateTime>,
}

impl<'a> TodayOverview<'a> {
    fn new(runs: &'a [RoutineRun], today: NaiveDate) -> Self {
        let mut waiting: Vec<&RoutineRun> = runs
            .iter()
            .filter(|run| run.status == RunStatus::WaitingForYou)
            .collect();
        waiting.sort_by_key(|run| run.started_at);
        let mut running: Vec<&RoutineRun> = runs
            .iter()
            .filter(|run| run.status == RunStatus::Running)
            .collect();
        running.sort_by_key(|run| run.started_at);
        let today_runs: Vec<&RoutineRun> = runs
            .iter()
            .filter(|run| run.local_start().date() == today)
            .collect();
        let mut finished: Vec<&RoutineRun> = today_runs
            .iter()
            .copied()
            .filter(|run| run.status == RunStatus::Succeeded)
            .collect();
        finished.sort_by_key(|run| std::cmp::Reverse(run.finished_at.unwrap_or(run.started_at)));
        Self {
            waiting,
            running,
            finished,
            runs_today: today_runs.len(),
            first_start: today_runs.iter().map(|run| run.local_start()).min(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentState {
    Working,
    WaitingForYou,
    Paused,
    Error,
    Free,
}

impl AgentState {
    fn tone(self) -> StatusTone {
        match self {
            Self::Working => StatusTone::Accent,
            Self::WaitingForYou => StatusTone::Warning,
            Self::Error => StatusTone::Error,
            Self::Paused | Self::Free => StatusTone::Neutral,
        }
    }

    fn label(self) -> SharedString {
        match self {
            Self::Working => t!("agent_ui.central.today.state.working"),
            Self::WaitingForYou => t!("agent_ui.central.today.state.waiting"),
            Self::Paused => t!("agent_ui.central.today.state.paused"),
            Self::Error => t!("agent_ui.central.today.state.error"),
            Self::Free => t!("agent_ui.central.today.state.free"),
        }
    }
}

/// `runs` is newest first, as the store keeps them.
fn agent_state(agent_id: &str, runs: &[RoutineRun], paused: bool) -> AgentState {
    let mut agent_runs = runs.iter().filter(|run| run.agent_id == agent_id);
    if agent_runs
        .clone()
        .any(|run| run.status == RunStatus::Running)
    {
        return AgentState::Working;
    }
    if agent_runs
        .clone()
        .any(|run| run.status == RunStatus::WaitingForYou)
    {
        return AgentState::WaitingForYou;
    }
    if paused {
        return AgentState::Paused;
    }
    match agent_runs.find(|run| run.status != RunStatus::Skipped && !run.ended_by_user) {
        Some(run) if matches!(run.status, RunStatus::Failed | RunStatus::Interrupted) => {
            AgentState::Error
        }
        _ => AgentState::Free,
    }
}

fn agents_over_token_limit(
    agents: &[TaskAgent],
    tokens_today: impl Fn(&str) -> u64,
) -> Vec<&TaskAgent> {
    agents
        .iter()
        .filter(|agent| {
            agent
                .limits
                .tokens_per_day
                .is_some_and(|limit| tokens_today(&agent.id) >= limit)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routines_view::estimated_progress;
    use agent_routines::RunTrigger;
    use chrono::{DateTime, TimeZone as _};
    use std::path::Path;
    use task_agents::{TaskAgentSource, parse_task_agent};

    fn agent(id: &str, frontmatter: &str) -> TaskAgent {
        parse_task_agent(
            Path::new(&format!("/app/.asylum/agents/{id}.md")),
            &format!("---\nname: {id}\n{frontmatter}---\nFaz."),
            TaskAgentSource::Personal,
        )
        .expect("agent should parse")
    }

    fn local(text: &str) -> DateTime<Utc> {
        let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").expect("valid time");
        Local
            .from_local_datetime(&naive)
            .earliest()
            .expect("local time exists")
            .with_timezone(&Utc)
    }

    fn run(agent: &TaskAgent, started: &str, status: RunStatus) -> RoutineRun {
        let mut run = RoutineRun::new(agent, RunTrigger::Manual, local(started));
        run.status = status;
        if status.is_finished() {
            run.finished_at = Some(run.started_at + chrono::Duration::minutes(10));
        }
        run
    }

    #[test]
    fn test_greeting_follows_the_hour() {
        let greetings: Vec<Greeting> = [0, 4, 5, 11, 12, 17, 18, 23]
            .into_iter()
            .map(Greeting::for_hour)
            .collect();
        assert_eq!(
            greetings,
            vec![
                Greeting::Evening,
                Greeting::Evening,
                Greeting::Morning,
                Greeting::Morning,
                Greeting::Afternoon,
                Greeting::Afternoon,
                Greeting::Evening,
                Greeting::Evening,
            ]
        );
    }

    #[test]
    fn test_today_overview_counts_and_order() {
        let revisor = agent("revisor", "");
        let today = local("2026-12-17 12:00").with_timezone(&Local).date_naive();
        let old_request = run(&revisor, "2026-12-16 16:00", RunStatus::WaitingForYou);
        let yesterday_done = run(&revisor, "2026-12-16 18:00", RunStatus::Succeeded);
        let morning_done = run(&revisor, "2026-12-17 08:00", RunStatus::Succeeded);
        let new_request = run(&revisor, "2026-12-17 09:00", RunStatus::WaitingForYou);
        let running = run(&revisor, "2026-12-17 10:00", RunStatus::Running);
        let failed = run(&revisor, "2026-12-17 10:30", RunStatus::Failed);
        let skipped = run(&revisor, "2026-12-17 11:00", RunStatus::Skipped);
        let runs = vec![
            skipped,
            failed,
            running.clone(),
            new_request.clone(),
            morning_done.clone(),
            yesterday_done,
            old_request.clone(),
        ];

        let overview = TodayOverview::new(&runs, today);
        let ids = |runs: &[&RoutineRun]| runs.iter().map(|run| run.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&overview.waiting), vec![old_request.id, new_request.id]);
        assert_eq!(ids(&overview.running), vec![running.id]);
        assert_eq!(ids(&overview.finished), vec![morning_done.id.clone()]);
        assert_eq!(overview.runs_today, 5);
        assert_eq!(overview.first_start, Some(morning_done.local_start()));

        let quiet = TodayOverview::new(&[], today);
        assert!(quiet.waiting.is_empty());
        assert_eq!(quiet.runs_today, 0);
        assert_eq!(quiet.first_start, None);
    }

    #[test]
    fn test_agent_state_priority() {
        let revisor = agent("revisor", "");
        let triagem = agent("triagem", "");
        let failed = run(&revisor, "2026-12-17 08:00", RunStatus::Failed);
        let succeeded = run(&revisor, "2026-12-17 09:00", RunStatus::Succeeded);
        let waiting = run(&revisor, "2026-12-17 10:00", RunStatus::WaitingForYou);
        let running = run(&revisor, "2026-12-17 11:00", RunStatus::Running);
        let skipped = run(&revisor, "2026-12-17 12:00", RunStatus::Skipped);
        let other_running = run(&triagem, "2026-12-17 12:00", RunStatus::Running);

        let newest_first = |runs: &[&RoutineRun]| {
            let mut runs: Vec<RoutineRun> = runs.iter().map(|run| (*run).clone()).collect();
            runs.sort_by_key(|run| std::cmp::Reverse(run.started_at));
            runs
        };

        assert_eq!(agent_state("revisor", &[], false), AgentState::Free);
        assert_eq!(
            agent_state("revisor", &newest_first(&[&other_running]), false),
            AgentState::Free
        );
        assert_eq!(
            agent_state(
                "revisor",
                &newest_first(&[&failed, &waiting, &running]),
                true
            ),
            AgentState::Working
        );
        assert_eq!(
            agent_state("revisor", &newest_first(&[&failed, &waiting]), true),
            AgentState::WaitingForYou
        );
        assert_eq!(
            agent_state("revisor", &newest_first(&[&failed]), true),
            AgentState::Paused
        );
        assert_eq!(
            agent_state("revisor", &newest_first(&[&failed, &skipped]), false),
            AgentState::Error
        );
        assert_eq!(
            agent_state("revisor", &newest_first(&[&failed, &succeeded]), false),
            AgentState::Free
        );
        let mut discarded = run(&revisor, "2026-12-17 13:00", RunStatus::Failed);
        discarded.ended_by_user = true;
        assert_eq!(
            agent_state("revisor", &newest_first(&[&succeeded, &discarded]), false),
            AgentState::Free
        );
        assert_eq!(AgentState::Working.tone(), StatusTone::Accent);
        assert_eq!(AgentState::WaitingForYou.tone(), StatusTone::Warning);
        assert_eq!(AgentState::Error.tone(), StatusTone::Error);
    }

    #[test]
    fn test_estimated_progress_uses_past_durations() {
        let revisor = agent("revisor", "");
        let current = run(&revisor, "2026-12-17 10:00", RunStatus::Running);
        assert_eq!(estimated_progress(&current, &[], current.started_at), 0.5);

        let mut short = run(&revisor, "2026-12-16 09:00", RunStatus::Succeeded);
        short.finished_at = Some(short.started_at + chrono::Duration::minutes(10));
        let mut long = run(&revisor, "2026-12-16 14:00", RunStatus::Succeeded);
        long.finished_at = Some(long.started_at + chrono::Duration::minutes(30));
        let mut failed = run(&revisor, "2026-12-16 16:00", RunStatus::Failed);
        failed.finished_at = Some(failed.started_at + chrono::Duration::hours(5));
        let history = vec![current.clone(), failed, long, short];

        let progress = |minutes: i64| {
            estimated_progress(
                &current,
                &history,
                current.started_at + chrono::Duration::minutes(minutes),
            )
        };
        assert_eq!(progress(0), 0.05);
        assert_eq!(progress(10), 0.5);
        assert_eq!(progress(60), 0.95);
    }

    #[test]
    fn test_lone_mention_opens_the_agent_menu() {
        assert!(ends_with_lone_mention("@"));
        assert!(ends_with_lone_mention("revise o PR @"));
        assert!(!ends_with_lone_mention("ana@"));
        assert!(!ends_with_lone_mention("@revisor"));
        assert!(!ends_with_lone_mention(""));
    }

    #[test]
    fn test_parse_agent_mention() {
        let revisor = agent("revisor", "command: revisar\n");
        let agents = vec![revisor];

        let (mention, prompt) = parse_agent_mention("  @Revisar  o PR #182 ", &agents);
        assert_eq!(mention.map(|agent| agent.id.as_str()), Some("revisor"));
        assert_eq!(prompt, "o PR #182");

        let (mention, prompt) = parse_agent_mention("@REVISOR", &agents);
        assert_eq!(mention.map(|agent| agent.id.as_str()), Some("revisor"));
        assert_eq!(prompt, "");

        let (mention, prompt) = parse_agent_mention("@ana revise isto", &agents);
        assert!(mention.is_none());
        assert_eq!(prompt, "@ana revise isto");

        let (mention, prompt) = parse_agent_mention("revise @revisor", &agents);
        assert!(mention.is_none());
        assert_eq!(prompt, "revise @revisor");
    }

    #[test]
    fn test_agent_activity_and_stats() {
        let revisor = agent("revisor", "");
        let triagem = agent("triagem", "");
        let today = local("2026-12-17 12:00").with_timezone(&Local).date_naive();
        let week_ago = run(&revisor, "2026-12-10 09:00", RunStatus::Succeeded);
        let mut monday = run(&revisor, "2026-12-14 09:00", RunStatus::Succeeded);
        monday.tokens = 1_000;
        let mut morning = run(&revisor, "2026-12-17 08:00", RunStatus::Failed);
        morning.tokens = 300;
        let skipped = run(&revisor, "2026-12-17 09:00", RunStatus::Skipped);
        let mut running = run(&revisor, "2026-12-17 10:00", RunStatus::Running);
        running.tokens = 200;
        let other = run(&triagem, "2026-12-17 11:00", RunStatus::Succeeded);
        let runs = vec![
            other,
            running.clone(),
            skipped.clone(),
            morning.clone(),
            monday,
            week_ago,
        ];

        let ids: Vec<String> = agent_activity(&runs, "revisor", today)
            .into_iter()
            .map(|run| run.id.clone())
            .collect();
        assert_eq!(ids, vec![running.id, skipped.id, morning.id]);

        assert_eq!(
            agent_stats(&runs, "revisor", today, today),
            AgentStats {
                runs: 2,
                done: 0,
                tokens: 500,
            }
        );
        let week_start = today - chrono::Duration::days(WEEK_DAYS - 1);
        assert_eq!(
            agent_stats(&runs, "revisor", week_start, today),
            AgentStats {
                runs: 3,
                done: 1,
                tokens: 1_500,
            }
        );
    }

    #[test]
    fn test_last_team_event_skips_quiet_runs() {
        let revisor = agent("revisor", "");
        let finished = run(&revisor, "2026-12-17 08:00", RunStatus::Succeeded);
        let mut discarded = run(&revisor, "2026-12-17 09:00", RunStatus::Failed);
        discarded.ended_by_user = true;
        let skipped = run(&revisor, "2026-12-17 10:00", RunStatus::Skipped);
        let runs = vec![skipped.clone(), discarded, finished.clone()];

        assert_eq!(
            routines_view::last_team_event(&runs).map(|run| run.id.as_str()),
            Some(finished.id.as_str())
        );
        assert!(routines_view::last_team_event(&[skipped]).is_none());
        assert!(routines_view::last_team_event(&[]).is_none());
    }

    #[test]
    fn test_agents_over_token_limit() {
        let limited = agent("revisor", "limits:\n  tokens_per_day: 100k\n");
        let unlimited = agent("triagem", "");
        let agents = vec![limited, unlimited];

        let usage = |tokens: u64| move |_: &str| tokens;
        assert!(agents_over_token_limit(&agents, usage(99_999)).is_empty());
        let over: Vec<&str> = agents_over_token_limit(&agents, usage(100_000))
            .into_iter()
            .map(|agent| agent.id.as_str())
            .collect();
        assert_eq!(over, vec!["revisor"]);
    }
}
