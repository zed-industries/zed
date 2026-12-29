use std::{any::Any, path::PathBuf, sync::Arc, time::Duration};

use anyhow::Result;
use engineering_engine::{DesignDocument, EngineStatus, HistoryStep, Problem, Recovery};
use gpui::{
    AnyElement, App, Entity, EntityId, EventEmitter, ExternalPaths, FocusHandle, Focusable,
    KeyContext, MouseButton, MouseDownEvent, Pixels, Point, PromptLevel, Subscription, Task,
    actions,
};
use language::Capability;
use project::{Project, ProjectEntryId, ProjectPath};
use serde_json::Value;
use ui::{CommonAnimationExt as _, Tooltip, prelude::*};
use workspace::{
    CombineFiles, Item, ItemNavHistory, OpenOptions, Pane, SaveIntent, Workspace,
    item::{ItemBufferKind, ItemEvent, ItemHandle, SaveOptions},
};

use crate::{
    Design, DesignEvent, Discipline, MenuChoice, PlacedMenu, Tool, ToolButton, open_files,
    side_panel::SidePanel,
};

const PANEL_WIDTH: Pixels = px(260.);
const PROBLEMS_HEIGHT: Pixels = px(180.);
const PLAYBACK_STEP: Duration = Duration::from_millis(500);

actions!(
    engineering_workbench,
    [
        /// Undoes the last change of the design.
        Undo,
        /// Redoes the last undone change of the design.
        Redo,
        /// Zooms in on the design.
        ZoomIn,
        /// Zooms out of the design.
        ZoomOut,
        /// Shows the whole design.
        ZoomToFit,
        /// Shows or hides the properties of the design.
        TogglePanel,
        /// Looks for mistakes in the design and lists them.
        CheckDesign,
        /// Shows how the design was built, step by step, or stops showing it.
        TogglePlayback,
        /// Rolls the history of the design back by one step.
        StepHistoryBack,
        /// Rolls the history of the design forward by one step.
        StepHistoryForward,
    ]
);

/// The part of a workbench that belongs to its discipline: the drawing area,
/// its tools, and what the panel beside it shows. Everything around it is a
/// [`WorkbenchView`].
pub trait WorkbenchCanvas: Render + Sized {
    /// What the engine sends to be drawn.
    type Scene: Send + Sync + 'static;

    const DISCIPLINE: Discipline;
    /// Names the canvas in key bindings, and its tabs in the database.
    const NAME: &'static str;
    /// What the panel shows, for the button that opens it.
    const PANEL_TITLE: &'static str;

    fn new(design: Entity<Design>, focus_handle: FocusHandle, cx: &mut Context<Self>) -> Self;

    fn read_scene(scene: &[u8]) -> Result<Self::Scene>;

    /// Tells the engine which part of the design this file shows.
    fn scene_arguments(document: &DesignDocument) -> Value;

    fn show_scene(&mut self, scene: Arc<Self::Scene>, cx: &mut Context<Self>);

    /// Shows an earlier step of the design, or the design itself again.
    fn show_playback(&mut self, _scene: Option<Arc<Self::Scene>>, _cx: &mut Context<Self>) {}

    /// Handles the actions of the tools and the zoom.
    fn register_actions(canvas: &Entity<Self>, view: Div, window: &Window) -> Div;

    fn tools(&self, cx: &Context<Self>) -> Vec<Tool>;

    /// What goes in a row of its own above the tools, if there are so many tools
    /// that they need one to themselves.
    fn tabs(&self, _: &Context<Self>) -> Option<Vec<Tool>> {
        None
    }

    /// The tools at the right end of the toolbar.
    fn end_tools(&self, _cx: &Context<Self>) -> Vec<Tool> {
        Vec::new()
    }

    fn render_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement;

    /// Whether a person is typing, so that letters are not commands.
    fn is_typing(&self, _cx: &App) -> bool {
        false
    }

    /// Whether a tool is in use that asks for something in the panel, which
    /// then shows even if a person closed it.
    fn needs_panel(&self) -> bool {
        false
    }

    /// Shows a step of the history for editing.
    fn select_step(&mut self, _step: &HistoryStep, _cx: &mut Context<Self>) {}

    fn is_step_selected(&self, _step: &HistoryStep) -> bool {
        false
    }

    /// What a right click on a step of the history offers, in groups.
    fn step_choices(&self, _step: &HistoryStep, _cx: &mut Context<Self>) -> Vec<Vec<MenuChoice>> {
        Vec::new()
    }

    /// What to make of two files of the project, for a person who drops one of
    /// them on the other in the project panel.
    const COMBINE: Option<CombineFiles> = None;

    /// Takes a file that a person dropped on the canvas. Otherwise it opens.
    fn take_file(&mut self, _: PathBuf, _: &mut Window, _: &mut Context<Self>) -> bool {
        false
    }

    /// Shows where a problem is, which can be before the first scene.
    fn show_problem(&mut self, _problem: &Problem, _cx: &mut Context<Self>) {}
}

/// Shown in place of a canvas that cannot draw.
pub fn canvas_error(error: SharedString) -> AnyElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .p_4()
        .child(Headline::new("Could not draw this design").size(HeadlineSize::Small))
        .child(Label::new(error).color(Color::Muted))
        .into_any_element()
}

/// The tab of a design: a canvas with the controls that every engine shares.
pub struct WorkbenchView<C: WorkbenchCanvas> {
    design: Entity<Design>,
    canvas: Entity<C>,
    focus_handle: FocusHandle,
    nav_history: Option<ItemNavHistory>,
    /// Whether a person closed the panel that the tool in use asked for.
    is_panel_dismissed: bool,
    step_menu: Option<PlacedMenu>,
    has_scene: bool,
    scene_error: Option<SharedString>,
    /// The version of the design that the canvas shows.
    scene_version: Option<u64>,
    is_loading_scene: bool,
    playback: Option<Playback>,
    check: Option<Check>,
    _load_scene: Task<()>,
    _subscriptions: [Subscription; 4],
}

struct Playback {
    /// The steps that the canvas shows, once it shows any.
    position: Option<usize>,
    _play: Task<()>,
}

/// What the engine found when it last looked for mistakes.
struct Check {
    problems: Option<Vec<Problem>>,
    /// The version of the design that was checked.
    version: u64,
    _run: Task<()>,
}

impl Check {
    fn summary(&self) -> String {
        let Some(problems) = &self.problems else {
            return "Checking…".into();
        };
        let errors = problems.iter().filter(|problem| problem.is_error).count();
        let count = |count: usize, name: &str| match count {
            1 => format!("1 {name}"),
            count => format!("{count} {name}s"),
        };
        match (errors, problems.len() - errors) {
            (0, 0) => "No problems found".into(),
            (errors, 0) => count(errors, "error"),
            (0, warnings) => count(warnings, "warning"),
            (errors, warnings) => {
                format!("{}, {}", count(errors, "error"), count(warnings, "warning"))
            }
        }
    }
}

/// Tells the workspace which file a design is and that all files of a project
/// are saved together.
struct DesignFile {
    entry_id: Option<ProjectEntryId>,
    project_path: ProjectPath,
    is_dirty: bool,
}

impl project::ProjectItem for DesignFile {
    fn try_open(
        _: &Entity<Project>,
        _: &ProjectPath,
        _: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        None
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        self.is_dirty
    }
}

pub enum WorkbenchViewEvent {
    UpdateTab,
}

impl<C: WorkbenchCanvas> WorkbenchView<C> {
    pub fn new(
        project: Entity<Project>,
        abs_path: PathBuf,
        project_path: ProjectPath,
        cx: &mut Context<Self>,
    ) -> Self {
        let design = cx.new(|cx| Design::new(C::DISCIPLINE, project, abs_path, project_path, cx));
        let focus_handle = cx.focus_handle();
        let canvas = cx.new(|cx| C::new(design.clone(), focus_handle.clone(), cx));
        let subscriptions = [
            cx.subscribe(&design, Self::handle_design_event),
            cx.observe(&design, |_, _, cx| cx.notify()),
            cx.observe(&canvas, |_, _, cx| cx.notify()),
            cx.observe_global::<SidePanel>(|_, cx| cx.notify()),
        ];
        Self {
            design,
            canvas,
            focus_handle,
            nav_history: None,
            is_panel_dismissed: false,
            step_menu: None,
            has_scene: false,
            scene_error: None,
            scene_version: None,
            is_loading_scene: false,
            playback: None,
            check: None,
            _load_scene: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    pub fn design(&self) -> &Entity<Design> {
        &self.design
    }

    pub fn canvas(&self) -> &Entity<C> {
        &self.canvas
    }

    pub fn has_scene(&self) -> bool {
        self.has_scene
    }

    fn handle_design_event(
        &mut self,
        _: Entity<Design>,
        event: &DesignEvent,
        cx: &mut Context<Self>,
    ) {
        if *event == DesignEvent::Changed {
            self.stop_playback(cx);
            self.load_scene(cx);
        }
        if *event == DesignEvent::CheckNeeded {
            self.check(cx);
        }
        cx.emit(WorkbenchViewEvent::UpdateTab);
    }

    fn load_scene(&mut self, cx: &mut Context<Self>) {
        let design = self.design.read(cx);
        let (Some(session), Some(document)) = (design.session().cloned(), design.document(cx))
        else {
            return;
        };
        let version = session.read(cx).design_version();
        // The engine answers in order, so asking again before it has drawn the
        // last version would only delay the edits that follow.
        if self.is_loading_scene || self.scene_version == Some(version) {
            return;
        }
        self.is_loading_scene = true;
        let arguments = C::scene_arguments(document);
        let scene = session.update(cx, |session, cx| {
            session.scene(arguments, C::read_scene, cx)
        });
        self._load_scene = cx.spawn(async move |this, cx| {
            let scene = scene.await;
            if let Err(error) = this.update(cx, |this, cx| {
                this.is_loading_scene = false;
                this.scene_version = Some(version);
                match scene {
                    Ok(scene) => {
                        this.has_scene = true;
                        this.scene_error = None;
                        this.canvas
                            .update(cx, |canvas, cx| canvas.show_scene(Arc::new(scene), cx));
                    }
                    Err(error) => {
                        let path = this.design.read(cx).abs_path().display();
                        log::error!("could not draw {path}: {error:#}");
                        this.scene_error = Some(format!("{error:#}").into());
                    }
                }
                this.load_scene(cx);
                cx.notify();
            }) {
                log::debug!("the design closed before it was drawn: {error}");
            }
        });
    }

    fn check_design(&mut self, _: &CheckDesign, _: &mut Window, cx: &mut Context<Self>) {
        self.check(cx);
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        let design = self.design.read(cx);
        let (Some(session), Some(document)) = (design.session().cloned(), design.document(cx))
        else {
            return;
        };
        let document = document.path.clone();
        if !session.read(cx).can_check() {
            return;
        }
        let version = session.read(cx).design_version();
        let found = session.update(cx, |session, cx| session.check(document, cx));
        let run = cx.spawn(async move |this, cx| {
            let found = found.await;
            let shown = this.update(cx, |this, cx| {
                match found {
                    Ok(problems) => {
                        if let Some(check) = &mut this.check {
                            check.problems = Some(problems);
                        }
                    }
                    Err(error) => {
                        this.check = None;
                        this.design
                            .update(cx, |design, cx| design.show_error(&error, cx));
                    }
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed while it was checked: {error}");
            }
        });
        self.check = Some(Check {
            problems: None,
            version,
            _run: run,
        });
        cx.notify();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn has_check(&self) -> bool {
        self.check.is_some()
    }

    /// Shows where a problem is, in this file or in another one.
    fn show_problem(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let problem = self
            .check
            .as_ref()
            .and_then(|check| check.problems.as_ref()?.get(index))
            .cloned();
        let Some(problem) = problem else {
            return;
        };
        window.focus(&self.focus_handle, cx);
        let design = self.design.read(cx);
        let is_here = match (&problem.document, design.document(cx)) {
            (Some(document), Some(shown)) => *document == shown.path,
            _ => true,
        };
        if is_here {
            self.canvas
                .update(cx, |canvas, cx| canvas.show_problem(&problem, cx));
            return;
        }
        let folder = design
            .session()
            .and_then(|session| session.read(cx).project().parent().map(PathBuf::from));
        let (Some(folder), Some(document), Some(workspace)) =
            (folder, &problem.document, Workspace::for_window(window, cx))
        else {
            return;
        };
        let path = folder.join(document.as_ref());
        let this = cx.weak_entity();
        // The workspace can ask this view about its file while it opens another.
        window.defer(cx, move |window, cx| {
            let opened = workspace.update(cx, |workspace, cx| {
                workspace.open_abs_path(path, OpenOptions::default(), window, cx)
            });
            cx.spawn(async move |cx| match opened.await {
                Ok(item) => cx.update(|cx| {
                    if let Some(view) = item.downcast::<Self>() {
                        let canvas = view.read(cx).canvas.clone();
                        canvas.update(cx, |canvas, cx| canvas.show_problem(&problem, cx));
                    }
                }),
                Err(error) => {
                    let shown = this.update(cx, |this, cx| {
                        this.design
                            .update(cx, |design, cx| design.show_error(&error, cx))
                    });
                    if let Err(closed) = shown {
                        log::debug!("the design closed before another opened: {closed}");
                    }
                }
            })
            .detach();
        });
    }

    fn toggle_playback(&mut self, _: &TogglePlayback, _: &mut Window, cx: &mut Context<Self>) {
        if self.playback.is_some() {
            self.stop_playback(cx);
            return;
        }
        let Some(session) = self.design.read(cx).session().cloned() else {
            return;
        };
        let scenes = session.update(cx, |session, cx| session.history_scenes(C::read_scene, cx));
        let play = cx.spawn(async move |this, cx| {
            let played = async {
                for (position, scene) in scenes.await?.into_iter().enumerate() {
                    this.update(cx, |this, cx| {
                        if let Some(playback) = &mut this.playback {
                            playback.position = Some(position);
                        }
                        this.canvas.update(cx, |canvas, cx| {
                            canvas.show_playback(Some(Arc::new(scene)), cx)
                        });
                        cx.notify();
                    })?;
                    cx.background_executor().timer(PLAYBACK_STEP).await;
                }
                anyhow::Ok(())
            }
            .await;
            let ended = this.update(cx, |this, cx| {
                if let Err(error) = played {
                    this.design
                        .update(cx, |design, cx| design.show_error(&error, cx));
                }
                this.stop_playback(cx);
            });
            if let Err(error) = ended {
                log::debug!("the design closed while it was played: {error}");
            }
        });
        self.playback = Some(Playback {
            position: None,
            _play: play,
        });
        cx.notify();
    }

    fn stop_playback(&mut self, cx: &mut Context<Self>) {
        if self.playback.take().is_some() {
            self.canvas
                .update(cx, |canvas, cx| canvas.show_playback(None, cx));
            cx.notify();
        }
    }

    fn step_history(&mut self, by: isize, cx: &mut Context<Self>) {
        let position = self.design.read(cx).session().and_then(|session| {
            let history = session.read(cx).state().history.as_ref()?;
            let position = history.position.checked_add_signed(by)?;
            (position <= history.steps.len()).then_some(position)
        });
        if let Some(position) = position {
            self.design
                .update(cx, |design, cx| design.roll_history(position, cx));
        }
    }

    fn toggle_panel(&mut self, _: &TogglePanel, _: &mut Window, cx: &mut Context<Self>) {
        let is_shown = self.shows_panel(cx);
        self.is_panel_dismissed = is_shown && self.canvas.read(cx).needs_panel();
        SidePanel::set_open(!is_shown, cx);
        cx.notify();
    }

    fn shows_panel(&self, cx: &App) -> bool {
        if self.canvas.read(cx).needs_panel() {
            !self.is_panel_dismissed
        } else {
            SidePanel::is_open(cx)
        }
    }

    fn open_step_menu(
        &mut self,
        index: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.design.read(cx).session() else {
            return;
        };
        let Some(history) = &session.read(cx).state().history else {
            return;
        };
        let Some(step) = history.steps.get(index).cloned() else {
            return;
        };
        let is_last_active = history.position == index + 1;
        let this = cx.weak_entity();
        let roll_back = MenuChoice::new("Roll Back to Here", move |_, cx| {
            let rolled = this.update(cx, |this, cx| {
                this.design
                    .update(cx, |design, cx| design.roll_history(index + 1, cx))
            });
            if let Err(error) = rolled {
                log::debug!("the design closed before the choice: {error}");
            }
        })
        .unavailable(is_last_active.then_some("The history already ends here"));
        let mut groups = self
            .canvas
            .update(cx, |canvas, cx| canvas.step_choices(&step, cx));
        groups.push(vec![roll_back]);
        let focus_handle = self.focus_handle.clone();
        let menu = PlacedMenu::open(
            groups,
            position,
            focus_handle,
            window,
            cx,
            |this: &mut Self| this.step_menu = None,
        );
        self.step_menu = Some(menu);
        cx.notify();
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<C> {
        let design = self.design.read(cx);
        let undo = ToolButton::new("undo", IconName::Undo, "Undo", Undo)
            .unavailable((!design.can_undo(cx)).then_some("Nothing to undo"));
        let redo = ToolButton::new("redo", IconName::Redo, "Redo", Redo)
            .unavailable((!design.can_redo(cx)).then_some("Nothing to redo"));
        let undo_tools = [Tool::Button(undo), Tool::Button(redo), Tool::Separator];
        let can_check = design
            .session()
            .is_some_and(|session| session.read(cx).can_check());
        let (tabs, mut tools, end_tools) = self.canvas.update(cx, |canvas, cx| {
            (canvas.tabs(cx), canvas.tools(cx), canvas.end_tools(cx))
        });
        if can_check {
            let check = ToolButton::new("check", IconName::ListTodo, "Check Design", CheckDesign);
            tools.extend([
                Tool::Separator,
                Tool::Button(check.active(self.check.is_some())),
            ]);
        }
        let render = |tool: Tool| tool.render(&self.focus_handle);
        let (first_row, second_row) = match tabs {
            Some(tabs) => (undo_tools.into_iter().chain(tabs).collect(), Some(tools)),
            None => {
                let tools: Vec<_> = undo_tools.into_iter().chain(tools).collect();
                (tools, None)
            }
        };
        let row = |tools: Vec<Tool>| {
            h_flex()
                .flex_1()
                .min_w_0()
                .flex_wrap()
                .gap_1()
                .children(tools.into_iter().map(render))
        };
        v_flex()
            .flex_none()
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .child(row(first_row))
                    .children(end_tools.into_iter().map(render)),
            )
            .children(second_row.map(|tools| {
                h_flex()
                    .w_full()
                    .debug_selector(|| "tool-row".into())
                    .child(row(tools))
            }))
    }

    /// The tabs that keep this file open as text, also in hidden workbench tabs.
    fn text_tabs(
        &self,
        workspace: &Workspace,
        cx: &Context<Self>,
    ) -> Vec<(Entity<Pane>, Box<dyn ItemHandle>)> {
        let Some(notice) = self.design.read(cx).notice() else {
            return Vec::new();
        };
        let holds_file = |item: &dyn ItemHandle| {
            let buffers = item.project_item_model_ids(cx);
            notice.text_buffers.iter().any(|id| buffers.contains(id))
        };
        let this = cx.entity_id();
        let panes = workspace.panes().iter();
        panes
            .flat_map(|pane| {
                let items = pane.read(cx).items();
                items
                    // This view is being updated, so it cannot be read.
                    .filter(|item| item.item_id() != this && holds_file(item.as_ref()))
                    .map(|item| (pane.clone(), item.boxed_clone()))
            })
            .collect()
    }

    fn show_text_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = Workspace::for_window(window, cx) else {
            return;
        };
        let tab = self.text_tabs(workspace.read(cx), cx).into_iter().next();
        let Some((_, item)) = tab else {
            self.offer_to_discard_text(window, cx);
            return;
        };
        // The workspace updates this view when it hides it.
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.reveal_item(item.as_ref(), window, cx);
            });
        });
    }

    fn close_text_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = Workspace::for_window(window, cx) else {
            return;
        };
        let tabs = self.text_tabs(workspace.read(cx), cx);
        if tabs.is_empty() {
            self.offer_to_discard_text(window, cx);
            return;
        }
        let design = self.design.clone();
        cx.spawn_in(window, async move |_, cx| {
            for (pane, item) in tabs {
                let id = item.item_id();
                let closed = pane.update_in(cx, |pane, window, cx| {
                    pane.close_item_by_id(id, SaveIntent::Close, window, cx)
                })?;
                closed.await?;
                if pane.read_with(cx, |pane, _| pane.items().any(|item| item.item_id() == id)) {
                    // The question about unsaved text was canceled.
                    return Ok(());
                }
            }
            design.update(cx, |design, cx| design.dismiss_notice(cx));
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn offer_to_discard_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Warning,
            "Discard the unsaved text changes of this file?",
            Some("No tab shows them any more. The file on disk and this design stay as they are."),
            &["Discard", "Cancel"],
            cx,
        );
        let design = self.design.clone();
        cx.spawn_in(window, async move |_, cx| {
            if answer.await? == 0 {
                design.update(cx, |design, cx| design.discard_text(cx));
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    /// The messages above the canvas, most urgent first.
    fn render_notices(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let mut notices = Vec::new();
        let row = |text: SharedString, color: Color| {
            h_flex()
                .flex_none()
                .w_full()
                .px_2()
                .py_1()
                .gap_2()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().surface_background)
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(color),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Label::new(text).size(LabelSize::Small)),
                )
        };
        let design = self.design.read(cx);
        let Some(session) = design.session() else {
            return notices;
        };
        let session = session.read(cx);
        let state = session.state();
        if !state.recoverable.is_empty() {
            let text = format!(
                "Unsaved work from an earlier session was found in {}.",
                state.recoverable.join(", ")
            );
            let recover = |recovery| {
                cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    this.design
                        .update(cx, |design, cx| design.recover(recovery, cx))
                })
            };
            notices.push(
                row(text.into(), Color::Warning)
                    .child(
                        Button::new("restore-work", "Restore")
                            .style(ButtonStyle::Filled)
                            .on_click(recover(Recovery::Restore)),
                    )
                    .child(
                        Button::new("discard-work", "Discard").on_click(recover(Recovery::Discard)),
                    )
                    .into_any_element(),
            );
        }
        if !state.changed_on_disk.is_empty() && session.has_unsaved_changes() {
            let text = format!(
                "{} changed on disk. Zee will not save over it.",
                state.changed_on_disk.join(", ")
            );
            notices.push(
                row(text.into(), Color::Warning)
                    .child(
                        Button::new("reload-design", "Discard My Changes and Reload").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.design
                                    .update(cx, |design, cx| design.discard_changes(cx))
                            }),
                        ),
                    )
                    .into_any_element(),
            );
        }
        if !state.problems.is_empty() {
            let text = format!("Not everything was read: {}", state.problems.join("; "));
            notices.push(row(text.into(), Color::Warning).into_any_element());
        }
        if let Some(notice) = design.notice() {
            let color = if notice.is_error {
                Color::Error
            } else {
                Color::Warning
            };
            let has_text = !notice.text_buffers.is_empty();
            notices.push(
                row(notice.text.clone(), color)
                    .when(has_text, |row| {
                        row.child(div().debug_selector(|| "show-text-file".into()).child(
                            Button::new("show-text-file", "Go to Text File").on_click(
                                cx.listener(|this, _, window, cx| this.show_text_file(window, cx)),
                            ),
                        ))
                        .child(
                            div().debug_selector(|| "close-text-file".into()).child(
                                Button::new("close-text-file", "Close Text File")
                                    .style(ButtonStyle::Filled)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_text_file(window, cx)
                                    })),
                            ),
                        )
                    })
                    .child(
                        IconButton::new("dismiss-notice", IconName::Close)
                            .icon_size(IconSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.design
                                    .update(cx, |design, cx| design.dismiss_notice(cx))
                            })),
                    )
                    .into_any_element(),
            );
        }
        notices
    }

    fn render_problems(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<C>> {
        let check = self.check.as_ref()?;
        let design = self.design.read(cx);
        let version = design.session()?.read(cx).design_version();
        let shown = design.document(cx).map(|document| document.path.clone());
        let is_outdated = check.problems.is_some() && check.version != version;
        let problems = check.problems.iter().flatten().enumerate();
        let rows = problems.map(|(index, problem)| {
            let (icon, color) = if problem.is_error {
                (IconName::XCircle, Color::Error)
            } else {
                (IconName::Warning, Color::Warning)
            };
            let mut detail: Vec<_> = problem.items.iter().map(|item| item.text.clone()).collect();
            if problem.document.is_some() && problem.document != shown {
                detail.extend(problem.document.clone());
            }
            h_flex()
                .id(("problem", index))
                .debug_selector(|| format!("problem-{index}"))
                .w_full()
                .px_2()
                .py_0p5()
                .gap_2()
                .hover(|row| row.bg(cx.theme().colors().element_hover))
                .child(Icon::new(icon).size(IconSize::Small).color(color))
                .child(Label::new(problem.text.clone()).size(LabelSize::Small))
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new(detail.join(" · "))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
                )
                .on_click(
                    cx.listener(move |this, _, window, cx| this.show_problem(index, window, cx)),
                )
        });
        Some(
            v_flex()
                .flex_none()
                .w_full()
                .max_h(PROBLEMS_HEIGHT)
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().panel_background)
                .child(
                    h_flex()
                        .flex_none()
                        .w_full()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .child(Label::new(check.summary()).size(LabelSize::Small))
                        .when(is_outdated, |header| {
                            header.child(
                                Label::new("before the last change")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            Button::new("check-again", "Check Again")
                                .label_size(LabelSize::Small)
                                .disabled(check.problems.is_none())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.check_design(&CheckDesign, window, cx)
                                })),
                        )
                        .child(
                            IconButton::new("close-check", IconName::Close)
                                .icon_size(IconSize::Small)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.check = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    v_flex()
                        .id("problems")
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .children(rows),
                ),
        )
    }

    /// The steps that built the design, for engines that keep them.
    fn render_history(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<C>> {
        let session = self.design.read(cx).session()?.read(cx);
        let history = session.state().history.as_ref()?;
        let count = history.steps.len();
        let is_playing = self.playback.is_some();
        let position = self
            .playback
            .as_ref()
            .and_then(|playback| playback.position)
            .unwrap_or(history.position);
        let is_empty = count == 0;
        let (icon, label) = if is_playing {
            (IconName::Stop, "Stop")
        } else {
            (IconName::PlayFilled, "Play History")
        };
        let buttons = [
            ToolButton::new(
                "history-back",
                IconName::ChevronLeft,
                "Step Back",
                StepHistoryBack,
            )
            .unavailable((history.position == 0).then_some("This is the start of the history")),
            ToolButton::new("history-play", icon, label, TogglePlayback)
                .active(is_playing)
                .unavailable(is_empty.then_some("There is no history yet")),
            ToolButton::new(
                "history-forward",
                IconName::ChevronRight,
                "Step Forward",
                StepHistoryForward,
            )
            .unavailable((history.position >= count).then_some("This is the end of the history")),
        ];
        let canvas = self.canvas.read(cx);
        let steps = history.steps.iter().enumerate().map(|(index, step)| {
            let is_active = index < position && !step.is_suppressed;
            let color = match &step.problem {
                Some(_) => Color::Error,
                None if is_active => Color::Default,
                None => Color::Disabled,
            };
            let tooltip = step.problem.clone().unwrap_or_else(|| step.kind.clone());
            let selected = step.clone();
            h_flex()
                .id(("history-step", index))
                .debug_selector(|| format!("history-step-{index}"))
                .flex_none()
                .px_2()
                .py_0p5()
                .rounded_sm()
                .border_1()
                .border_color(if canvas.is_step_selected(step) {
                    cx.theme().colors().border_focused
                } else {
                    cx.theme().colors().border_variant
                })
                .hover(|step| step.bg(cx.theme().colors().element_hover))
                .child(
                    Label::new(step.name.clone())
                        .size(LabelSize::Small)
                        .color(color),
                )
                .tooltip(Tooltip::text(tooltip))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.canvas
                        .update(cx, |canvas, cx| canvas.select_step(&selected, cx))
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_step_menu(index, event.position, window, cx);
                    }),
                )
        });
        Some(
            h_flex()
                .flex_none()
                .w_full()
                .px_2()
                .py_1()
                .gap_1()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().toolbar_background)
                .children(buttons.map(|button| button.render(&self.focus_handle)))
                .child(ui::Divider::vertical())
                .child(
                    h_flex()
                        .id("history-steps")
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .overflow_x_scroll()
                        .children(steps)
                        .when(is_empty, |steps| {
                            steps.child(
                                Label::new("The steps of the design appear here.")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        }),
                )
                .children(self.step_menu.as_ref().map(PlacedMenu::render)),
        )
    }

    fn render_zoom_controls(&self, cx: &Context<Self>) -> impl IntoElement + use<C> {
        let buttons = [
            ToolButton::new("zoom-out", IconName::Dash, "Zoom Out", ZoomOut),
            ToolButton::new("zoom-in", IconName::Plus, "Zoom In", ZoomIn),
            ToolButton::new("zoom-to-fit", IconName::Maximize, "Zoom to Fit", ZoomToFit),
        ];
        h_flex()
            .absolute()
            .right_2()
            .bottom_2()
            .p_0p5()
            .gap_0p5()
            .occlude()
            .elevation_2(cx)
            .children(buttons.map(|button| button.render(&self.focus_handle)))
    }

    /// The panel beside the canvas, or the narrow strip that brings it back.
    fn render_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let title = C::PANEL_TITLE;
        let is_shown = self.shows_panel(cx);
        let (icon, label) = if is_shown {
            (IconName::ChevronRight, format!("Hide {title}"))
        } else {
            (IconName::ChevronLeft, format!("Show {title}"))
        };
        let toggle = div().debug_selector(|| "toggle-panel".into()).child(
            ToolButton::new("toggle-panel", icon, label, TogglePanel).render(&self.focus_handle),
        );
        let content = is_shown.then(|| {
            self.canvas
                .update(cx, |canvas, cx| canvas.render_panel(window, cx))
        });
        let colors = cx.theme().colors();
        let panel = v_flex()
            .h_full()
            .flex_none()
            .border_l_1()
            .border_color(colors.border)
            .bg(colors.panel_background);
        let Some(content) = content else {
            return panel.p_0p5().child(toggle).into_any_element();
        };
        panel
            .w(PANEL_WIDTH)
            .child(
                h_flex()
                    .flex_none()
                    .justify_between()
                    .pl_2()
                    .pr_0p5()
                    .pt_0p5()
                    .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
                    .child(toggle),
            )
            .child(
                v_flex()
                    .id("design-panel")
                    .debug_selector(|| "design-panel".into())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .p_2()
                    .gap_1()
                    .overflow_y_scroll()
                    .child(content),
            )
            .into_any_element()
    }

    fn render_loading(&self, step: impl Into<SharedString>, cx: &App) -> AnyElement {
        let file_name = self.design.read(cx).file_name().clone();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                Icon::new(IconName::LoadCircle)
                    .size(IconSize::Medium)
                    .color(Color::Muted)
                    .with_rotate_animation(2),
            )
            .child(Headline::new(file_name).size(HeadlineSize::Small))
            .child(Label::new(step).color(Color::Muted))
            .into_any_element()
    }

    fn render_message(
        &self,
        title: impl Into<SharedString>,
        detail: impl Into<SharedString>,
        action: Option<&'static str>,
        cx: &Context<Self>,
    ) -> AnyElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .p_4()
            .child(Headline::new(title).size(HeadlineSize::Small))
            .child(Label::new(detail).color(Color::Muted))
            .when_some(action, |message, action| {
                message.child(
                    div().debug_selector(|| "retry-engine".into()).child(
                        Button::new("retry-engine", action)
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.design.update(cx, |design, cx| design.retry(cx))
                            })),
                    ),
                )
            })
            .into_any_element()
    }

    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let design = self.design.read(cx);
        if let Some(error) = design.error() {
            let title = "Could not open this design";
            return self.render_message(title, error.clone(), Some("Retry"), cx);
        }
        let Some(session) = design.session() else {
            return self.render_loading("Opening the project…", cx);
        };
        let session = session.read(cx);
        let engine = session.engine_name();
        match session.status() {
            EngineStatus::Starting => {
                return self.render_loading(format!("Starting {engine}…"), cx);
            }
            EngineStatus::Failed(reason) => {
                let title = format!("{engine} stopped");
                return self.render_message(title, reason.clone(), Some("Restart"), cx);
            }
            EngineStatus::Ready => {}
        }
        if design.document(cx).is_none() {
            let project = session.project().display();
            return self.render_message(
                "This file is not part of the open project",
                format!("{project} does not use {}.", design.file_name()),
                None,
                cx,
            );
        }
        if let Some(error) = &self.scene_error {
            return self.render_message("Could not draw this design", error.clone(), None, cx);
        }
        if !self.has_scene {
            return self.render_loading("Drawing the design…", cx);
        }
        if !self.canvas.read(cx).needs_panel() {
            self.is_panel_dismissed = false;
        }
        let panel = self.render_panel(window, cx);
        v_flex()
            .size_full()
            .child(self.render_toolbar(cx))
            .children(self.render_notices(cx))
            .child(
                h_flex()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.canvas.clone())
                            .child(self.render_zoom_controls(cx)),
                    )
                    .child(panel),
            )
            .children(self.render_problems(cx))
            .children(self.render_history(cx))
            .into_any_element()
    }
}

impl<C: WorkbenchCanvas> EventEmitter<WorkbenchViewEvent> for WorkbenchView<C> {}

impl<C: WorkbenchCanvas> Focusable for WorkbenchView<C> {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl<C: WorkbenchCanvas> Item for WorkbenchView<C> {
    type Event = WorkbenchViewEvent;

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.design.read(cx).file_name().clone()
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let path = self.design.read(cx).abs_path();
        Some(SharedString::new(path.to_string_lossy()))
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        Some(self.design.read(cx).project_path().clone())
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn capability(&self, _: &App) -> Capability {
        Capability::ReadWrite
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        visit: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        let design = self.design.read(cx);
        let Some(session) = design.session() else {
            return;
        };
        let project_path = design.project_path().clone();
        let entry = design.project().read(cx).entry_for_path(&project_path, cx);
        let file = DesignFile {
            entry_id: entry.map(|entry| entry.id),
            project_path,
            is_dirty: design.is_dirty(cx),
        };
        visit(session.entity_id(), &file);
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.design.read(cx).is_dirty(cx)
    }

    fn can_save(&self, cx: &App) -> bool {
        self.design.read(cx).is_ready(cx)
    }

    fn save(
        &mut self,
        options: SaveOptions,
        _: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let saved = self
            .design
            .update(cx, |design, cx| design.save(options, cx));
        let workspace = Workspace::for_window(window, cx).map(|workspace| workspace.downgrade());
        cx.spawn_in(window, async move |_, cx| {
            if let Some((file, workspace)) = saved.await?.zip(workspace) {
                open_files(&workspace, C::DISCIPLINE.kind, vec![file], cx).await?;
            }
            Ok(())
        })
    }

    fn handle_drop(
        &self,
        active_pane: &Pane,
        dropped: &dyn Any,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        // At a side of the pane, the file opens beside the design.
        if active_pane.drag_split_direction.is_some() {
            return false;
        }
        let file = if let Some(entry) = dropped.downcast_ref::<ProjectEntryId>() {
            let project = self.design.read(cx).project().read(cx);
            let path = project.path_for_entry(*entry, cx);
            path.and_then(|path| project.absolute_path(&path, cx))
        } else if let Some(paths) = dropped.downcast_ref::<ExternalPaths>() {
            match paths.paths() {
                [path] => Some(path.clone()),
                _ => None,
            }
        } else {
            None
        };
        file.is_some_and(|file| {
            self.canvas
                .update(cx, |canvas, cx| canvas.take_file(file, window, cx))
        })
    }

    fn reload(
        &mut self,
        _: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.design.update(cx, |design, cx| design.reload(cx))
    }

    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        match event {
            WorkbenchViewEvent::UpdateTab => emit(ItemEvent::UpdateTab),
        }
    }

    fn set_nav_history(&mut self, history: ItemNavHistory, _: &mut Window, _: &mut Context<Self>) {
        self.nav_history = Some(history);
    }

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let design = self.design.read(cx);
        let project_path = design.project_path().clone();
        let abs_path = design.abs_path().to_path_buf();
        if let Some(history) = &mut self.nav_history {
            history.push_path(project_path, abs_path, cx);
        }
    }
}

impl<C: WorkbenchCanvas> Render for WorkbenchView<C> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("EngineeringView");
        key_context.add(C::NAME);
        // Single letters are commands, except where a person types.
        key_context.add(if self.canvas.read(cx).is_typing(cx) {
            "editing"
        } else {
            "not_editing"
        });
        let view = v_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .key_context(key_context);
        C::register_actions(&self.canvas, view, window)
            .on_action(cx.listener(|this, _: &Undo, _, cx| {
                this.design.update(cx, |design, cx| design.undo(cx))
            }))
            .on_action(cx.listener(|this, _: &Redo, _, cx| {
                this.design.update(cx, |design, cx| design.redo(cx))
            }))
            .on_action(cx.listener(Self::toggle_panel))
            .on_action(cx.listener(Self::toggle_playback))
            .on_action(cx.listener(Self::check_design))
            .on_action(cx.listener(|this, _: &StepHistoryBack, _, cx| this.step_history(-1, cx)))
            .on_action(cx.listener(|this, _: &StepHistoryForward, _, cx| this.step_history(1, cx)))
            .bg(cx.theme().colors().editor_background)
            .child(self.render_body(window, cx))
    }
}
