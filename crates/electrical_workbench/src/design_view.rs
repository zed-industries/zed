use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, ensure};
use engineering_engine::{
    DesignDocument, EngineSession, EngineStatus, SessionEvent, kelvin::Kelvin,
};
use gpui::{
    Bounds, Entity, EventEmitter, FocusHandle, Focusable, MouseButton, MouseMoveEvent, PinchEvent,
    Pixels, Point, ScrollDelta, ScrollEvent, Size, Subscription, Task, actions, canvas,
};
use language::Capability;
use project::{Project, ProjectPath, trusted_worktrees::TrustedWorktrees};
use serde_json::json;
use ui::{Tooltip, prelude::*};
use workspace::{
    Item, ItemNavHistory,
    item::{ItemBufferKind, ItemEvent},
};

use crate::{
    drawing::Drawing,
    viewport::{Viewport, middle},
};

const ZOOM_STEP: f32 = 1.25;
/// How far a scroll has to go to zoom by a factor of e.
const SCROLL_PER_ZOOM: f32 = 300.;
const WHEEL_LINE: Pixels = px(20.);

actions!(
    electrical_workbench,
    [
        /// Zooms in on the design.
        ZoomIn,
        /// Zooms out of the design.
        ZoomOut,
        /// Shows the whole design.
        ZoomToFit,
    ]
);

/// A schematic or board, shown from the engine session of its project.
pub struct DesignView {
    project: Entity<Project>,
    pub(crate) abs_path: Arc<Path>,
    project_path: ProjectPath,
    file_name: SharedString,
    focus_handle: FocusHandle,
    nav_history: Option<ItemNavHistory>,
    session: Option<Entity<EngineSession>>,
    error: Option<SharedString>,
    drawing: Option<Arc<Drawing>>,
    drawing_error: Option<SharedString>,
    /// The revision of the drawing, or of the one that is being loaded.
    drawing_revision: Option<u64>,
    viewport: Option<Viewport>,
    canvas_bounds: Bounds<Pixels>,
    drag_position: Option<Point<Pixels>>,
    #[cfg(target_os = "macos")]
    canvas: Option<Result<crate::canvas::Canvas, SharedString>>,
    _load_drawing: Task<()>,
    _connect: Task<()>,
    _session_events: Option<Subscription>,
}

pub enum DesignViewEvent {
    UpdateTab,
}

impl DesignView {
    pub fn new(
        project: Entity<Project>,
        abs_path: PathBuf,
        project_path: ProjectPath,
        cx: &mut Context<Self>,
    ) -> Self {
        let file_name = SharedString::new(
            abs_path
                .file_name()
                .unwrap_or(abs_path.as_os_str())
                .to_string_lossy(),
        );
        let mut this = Self {
            project,
            abs_path: abs_path.into(),
            project_path,
            file_name,
            focus_handle: cx.focus_handle(),
            nav_history: None,
            session: None,
            error: None,
            drawing: None,
            drawing_error: None,
            drawing_revision: None,
            viewport: None,
            canvas_bounds: Bounds::default(),
            drag_position: None,
            #[cfg(target_os = "macos")]
            canvas: None,
            _load_drawing: Task::ready(()),
            _connect: Task::ready(()),
            _session_events: None,
        };
        this.connect(cx);
        this
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        if let Err(error) = self.require_trust(cx) {
            self.error = Some(format!("{error:#}").into());
            cx.notify();
            return;
        }
        let design = self.abs_path.clone();
        self._connect = cx.spawn(async move |this, cx| {
            let project = cx
                .background_spawn(async move { Kelvin::project_file(&design) })
                .await;
            if let Err(error) = this.update(cx, |this, cx| {
                match project {
                    Ok(project) => {
                        let session = EngineSession::for_project(
                            Arc::new(Kelvin::locate()),
                            project.into(),
                            cx,
                        );
                        this._session_events =
                            Some(cx.subscribe(&session, Self::handle_session_event));
                        this.session = Some(session);
                        this.load_drawing(cx);
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            }) {
                log::debug!("the design closed before its engine started: {error}");
            }
        });
        cx.notify();
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        match &self.session {
            Some(session) => session.update(cx, |session, cx| session.restart(cx)),
            None => self.connect(cx),
        }
    }

    /// The engine reads files that a design names, and runs outside Zee.
    fn require_trust(&self, cx: &mut App) -> Result<()> {
        let project = self.project.read(cx);
        ensure!(
            project.is_local(),
            "Electrical CAD requires a local project."
        );
        let worktree = self.project_path.worktree_id;
        let store = project.worktree_store();
        let trust =
            TrustedWorktrees::try_get_global(cx).context("Project trust is unavailable.")?;
        ensure!(
            trust.update(cx, |trust, cx| trust.require_trust(&store, worktree, cx)),
            "Electrical CAD is disabled in restricted projects. Trust the project, then retry."
        );
        Ok(())
    }

    fn handle_session_event(
        &mut self,
        _: Entity<EngineSession>,
        event: &SessionEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            // A restarted engine counts its revisions from zero again.
            SessionEvent::StatusChanged => self.drawing_revision = None,
            SessionEvent::DesignChanged => self.load_drawing(cx),
        }
        cx.emit(DesignViewEvent::UpdateTab);
        cx.notify();
    }

    fn document<'a>(&self, cx: &'a App) -> Option<&'a DesignDocument> {
        let session = self.session.as_ref()?.read(cx);
        let folder = session.project().parent()?;
        session
            .state()
            .documents
            .iter()
            .find(|document| folder.join(document.path.as_ref()) == *self.abs_path)
    }

    fn load_drawing(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let Some(document) = self.document(cx) else {
            return;
        };
        let page = document.pages.first().cloned();
        let revision = session.read(cx).state().revision;
        if self.drawing_revision == Some(revision) {
            return;
        }
        self.drawing_revision = Some(revision);
        let is_board = self
            .abs_path
            .extension()
            .is_some_and(|extension| extension == "kicad_pcb");
        let arguments = match page {
            _ if is_board => json!({ "view": "board" }),
            Some(page) => json!({ "view": "schematic", "sheet": page }),
            None => json!({ "view": "schematic" }),
        };
        let drawing = session.update(cx, |session, cx| {
            session.query_as::<Drawing>("scene", arguments, cx)
        });
        self._load_drawing = cx.spawn(async move |this, cx| {
            let drawing = drawing.await;
            if let Err(error) = this.update(cx, |this, cx| {
                match drawing {
                    Ok(drawing) => {
                        this.drawing = Some(Arc::new(drawing));
                        this.drawing_error = None;
                    }
                    Err(error) => {
                        log::error!("could not draw {}: {error:#}", this.abs_path.display());
                        this.drawing_error = Some(format!("{error:#}").into());
                    }
                }
                cx.notify();
            }) {
                log::debug!("the design closed before it was drawn: {error}");
            }
        });
    }

    fn change_viewport(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Viewport, Size<Pixels>),
    ) {
        if let Some(viewport) = &mut self.viewport {
            change(viewport, self.canvas_bounds.size);
            cx.notify();
        }
    }

    fn zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.change_viewport(cx, |viewport, size| {
            viewport.zoom(ZOOM_STEP, middle(size), size)
        });
    }

    fn zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.change_viewport(cx, |viewport, size| {
            viewport.zoom(1. / ZOOM_STEP, middle(size), size)
        });
    }

    fn zoom_to_fit(&mut self, _: &ZoomToFit, _: &mut Window, cx: &mut Context<Self>) {
        self.viewport = None;
        cx.notify();
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(WHEEL_LINE);
        let position = event.position - self.canvas_bounds.origin;
        // As in KiCad, a trackpad pans and a wheel zooms.
        let is_wheel = matches!(event.delta, ScrollDelta::Lines(_));
        self.change_viewport(cx, |viewport, size| {
            if is_wheel || event.modifiers.platform || event.modifiers.control {
                let factor = (delta.y.as_f32() / SCROLL_PER_ZOOM).exp();
                viewport.zoom(factor, position, size);
            } else {
                viewport.pan(delta);
            }
        });
        cx.stop_propagation();
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        let position = event.position - self.canvas_bounds.origin;
        self.change_viewport(cx, |viewport, size| {
            viewport.zoom(1. + event.delta, position, size)
        });
        cx.stop_propagation();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(previous) = self.drag_position else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Middle) {
            self.drag_position = None;
            return;
        }
        self.drag_position = Some(event.position);
        self.change_viewport(cx, |viewport, _| viewport.pan(event.position - previous));
    }

    #[cfg(target_os = "macos")]
    fn native_canvas(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<gpui::NativeView, SharedString> {
        use crate::canvas::Canvas;

        // A native view cannot follow its tab into another window.
        if let Some(Ok(canvas)) = &self.canvas
            && canvas.window() != window.window_handle()
        {
            self.canvas = None;
        }
        self.canvas
            .get_or_insert_with(|| {
                Canvas::new(window, cx).map_err(|error| {
                    log::error!("could not create a canvas: {error:#}");
                    format!("{error:#}").into()
                })
            })
            .as_ref()
            .map(|canvas| canvas.view())
            .map_err(Clone::clone)
    }

    #[cfg(not(target_os = "macos"))]
    fn native_canvas(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Result<gpui::Empty, SharedString> {
        Err("Zee draws designs only on macOS for now.".into())
    }

    fn paint_drawing(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.canvas_bounds = bounds;
        let Some(drawing) = self.drawing.clone() else {
            return;
        };
        let Some(extent) = drawing.extent else {
            return;
        };
        let viewport = *self
            .viewport
            .get_or_insert_with(|| Viewport::fitting(extent, bounds.size));
        #[cfg(target_os = "macos")]
        if let Some(Ok(canvas)) = &mut self.canvas {
            let shown = canvas.show(crate::canvas::Frame {
                drawing,
                viewport,
                size: bounds.size,
                scale_factor: window.scale_factor(),
            });
            match shown {
                Ok(true) => {}
                Ok(false) => {
                    let this = cx.weak_entity();
                    window.on_next_frame(move |_, cx| {
                        if let Err(error) = this.update(cx, |_, cx| cx.notify()) {
                            log::debug!("the design closed before its next frame: {error}");
                        }
                    });
                }
                Err(error) => {
                    log::error!("{error:#}");
                    self.canvas = Some(Err(format!("{error:#}").into()));
                    cx.notify();
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (viewport, window, cx);
    }

    fn render_drawing(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Some(error) = &self.drawing_error {
            return self.render_message("Could not draw this design", error.clone(), None, cx);
        }
        if self.drawing.is_none() {
            return self.render_message("Drawing design…", "", None, cx);
        }
        let native_canvas = match self.native_canvas(window, cx) {
            Ok(native_canvas) => native_canvas,
            Err(error) => {
                return self.render_message("Could not draw this design", error, None, cx);
            }
        };
        let this = cx.entity();
        div()
            .relative()
            .size_full()
            .child(native_canvas)
            .child(
                // The canvas would keep the mouse from this view, so an
                // element in front of it takes all input.
                div()
                    .id("design-canvas")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .on_scroll(cx.listener(Self::handle_scroll))
                    .on_pinch(cx.listener(Self::handle_pinch))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(|this, event: &gpui::MouseDownEvent, _, _| {
                            this.drag_position = Some(event.position);
                        }),
                    )
                    .on_mouse_move(cx.listener(Self::handle_mouse_move))
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, cx| {
                                this.update(cx, |this, cx| this.paint_drawing(bounds, window, cx))
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(self.render_zoom_controls(cx))
            .into_any_element()
    }

    fn render_zoom_controls(&self, cx: &Context<Self>) -> impl IntoElement {
        h_flex()
            .absolute()
            .right_2()
            .bottom_2()
            .p_0p5()
            .gap_0p5()
            .occlude()
            .elevation_2(cx)
            .child(
                IconButton::new("zoom-out", IconName::Dash)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Zoom Out", &ZoomOut, cx))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.zoom_out(&ZoomOut, window, cx);
                    })),
            )
            .child(
                IconButton::new("zoom-in", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Zoom In", &ZoomIn, cx))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.zoom_in(&ZoomIn, window, cx);
                    })),
            )
            .child(
                IconButton::new("zoom-to-fit", IconName::Maximize)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Zoom to Fit", &ZoomToFit, cx))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.zoom_to_fit(&ZoomToFit, window, cx);
                    })),
            )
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
                            .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                    ),
                )
            })
            .into_any_element()
    }

    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Some(error) = &self.error {
            return self.render_message(
                "Could not open this design",
                error.clone(),
                Some("Retry"),
                cx,
            );
        }
        let Some(session) = &self.session else {
            return self.render_message("Opening design…", "", None, cx);
        };
        let session = session.read(cx);
        match session.status() {
            EngineStatus::Starting => self.render_message(
                "Opening design…",
                format!("Starting {}", session.engine_name()),
                None,
                cx,
            ),
            EngineStatus::Failed(reason) => self.render_message(
                format!("{} stopped", session.engine_name()),
                reason.clone(),
                Some("Restart"),
                cx,
            ),
            EngineStatus::Ready => match self.document(cx) {
                Some(_) => self.render_drawing(window, cx),
                None => self.render_message(
                    "This file is not part of the open project",
                    format!(
                        "{} does not use {}.",
                        session.project().display(),
                        self.file_name
                    ),
                    None,
                    cx,
                ),
            },
        }
    }
}

impl EventEmitter<DesignViewEvent> for DesignView {}

impl Focusable for DesignView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for DesignView {
    type Event = DesignViewEvent;

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.file_name.clone()
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::new(self.abs_path.to_string_lossy()))
    }

    fn active_project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn capability(&self, _: &App) -> Capability {
        Capability::ReadOnly
    }

    fn to_item_events(event: &Self::Event, emit: &mut dyn FnMut(ItemEvent)) {
        match event {
            DesignViewEvent::UpdateTab => emit(ItemEvent::UpdateTab),
        }
    }

    fn set_nav_history(&mut self, history: ItemNavHistory, _: &mut Window, _: &mut Context<Self>) {
        self.nav_history = Some(history);
    }

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(history) = &mut self.nav_history {
            history.push_path(self.project_path.clone(), self.abs_path.to_path_buf(), cx);
        }
    }
}

impl Render for DesignView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .key_context("DesignView")
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::zoom_to_fit))
            .bg(cx.theme().colors().editor_background)
            .child(self.render_body(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use collections::HashSet;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use project::trusted_worktrees::{self, PathTrust};
    use workspace::Workspace;

    use super::*;

    const BOARD: &str = r#"(kicad_pcb
	(version 20241229)
	(generator "pcbnew")
	(generator_version "9.0")
	(general (thickness 1.6))
	(paper "A4")
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
	(net 0 "")
	(segment (start 10 10) (end 20 10) (width 0.2) (layer "F.Cu") (net 0) (uuid "00000000-0000-4000-8000-000000000001"))
)
"#;

    fn click_retry(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        let button = cx.debug_bounds("retry-engine").unwrap();
        cx.simulate_click(button.center(), Modifiers::default());
    }

    fn wait_until(
        view: &Entity<DesignView>,
        cx: &mut VisualTestContext,
        is_expected: impl Fn(&DesignView, &App) -> bool,
    ) {
        for _ in 0..500 {
            cx.run_until_parked();
            if view.read_with(cx, |view, cx| is_expected(view, cx)) {
                return;
            }
            // The engine is a real process, so the test clock cannot stand in.
            std::thread::sleep(Duration::from_millis(20));
        }
        view.read_with(cx, |view, cx| {
            let status = view
                .session
                .as_ref()
                .map(|session| session.read(cx).status().clone());
            panic!("the view stayed at {status:?}, error {:?}", view.error);
        });
    }

    fn has_opened(view: &DesignView, cx: &App) -> bool {
        view.document(cx).is_some()
            && view
                .session
                .as_ref()
                .is_some_and(|session| *session.read(cx).status() == EngineStatus::Ready)
    }

    #[gpui::test]
    async fn test_restarts_a_killed_engine(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        let board = root.join("a.kicad_pcb");
        std::fs::write(&board, BOARD).unwrap();
        std::fs::write(root.join("a.kicad_pro"), "{}").unwrap();

        let file_system = fs::RealFs::new(None, cx.executor());
        let project = Project::test_with_worktree_trust(file_system, [root.as_path()], cx).await;
        let project_path = project.read_with(cx, |project, cx| {
            project.project_path_for_absolute_path(&board, cx).unwrap()
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let view =
                cx.new(|cx| DesignView::new(project.clone(), board, project_path.clone(), cx));
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        view.read_with(cx, |view, _| {
            assert!(view.error.as_ref().unwrap().contains("restricted"));
            assert!(view.session.is_none());
        });

        cx.update(|_, cx| {
            let store = project.read(cx).worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .unwrap()
                .update(cx, |trust, cx| {
                    let worktree = PathTrust::Worktree(project_path.worktree_id);
                    trust.trust(&store, HashSet::from_iter([worktree]), cx);
                });
        });
        click_retry(cx);
        wait_until(&view, cx, has_opened);

        let session = view.read_with(cx, |view, _| view.session.clone().unwrap());
        let process = session.read_with(cx, |session, _| session.process_id().unwrap());
        let killed = smol::process::Command::new("kill")
            .args(["-9", &process.to_string()])
            .status()
            .await
            .unwrap();
        assert!(killed.success());
        wait_until(&view, cx, |view, cx| {
            let session = view.session.as_ref().unwrap().read(cx);
            matches!(session.status(), EngineStatus::Failed(_))
        });

        click_retry(cx);
        wait_until(&view, cx, has_opened);
        let restarted = session.read_with(cx, |session, _| session.process_id().unwrap());
        assert_ne!(process, restarted);
    }
}
