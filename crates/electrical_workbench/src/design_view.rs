use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, ensure};
use engineering_engine::{
    DesignDocument, EngineSession, EngineStatus, SessionEvent, kelvin::Kelvin,
};
use gpui::{
    Bounds, ClickEvent, DismissEvent, Entity, EntityId, EventEmitter, FocusHandle, Focusable,
    KeyContext, MouseButton, MouseMoveEvent, PinchEvent, Pixels, Point, Rgba, ScrollDelta,
    ScrollEvent, Size, Subscription, Task, actions, anchored, canvas, deferred,
};
use language::Capability;
use project::{
    LocalEditReservation, Project, ProjectEntryId, ProjectPath, trusted_worktrees::TrustedWorktrees,
};
use serde::Deserialize;
use serde_json::json;
use ui::{CommonAnimationExt as _, ContextMenu, Tooltip, prelude::*};
use workspace::{
    Item, ItemNavHistory,
    item::{ItemBufferKind, ItemEvent, SaveOptions},
};

use crate::{
    drawing::{Drawing, Layer},
    inspector::{Inspector, InspectorEvent, ItemProperties},
    viewport::{Viewport, middle},
};

mod editing;

use editing::{Drag, Notice};

const ZOOM_STEP: f32 = 1.25;
/// How far a scroll has to go to zoom by a factor of e.
const SCROLL_PER_ZOOM: f32 = 300.;
const WHEEL_LINE: Pixels = px(20.);
/// How far from an item a click still hits it, in points, as in KiCad.
const CLICK_REACH: f32 = 5.;
const NANOMETRES: f32 = 1_000_000.;
const PANEL_WIDTH: Pixels = px(260.);

/// The layers in the order of KiCad's panel, after the copper.
const LAYER_ORDER: [&str; 18] = [
    "F.Adhes",
    "B.Adhes",
    "F.Paste",
    "B.Paste",
    "F.SilkS",
    "B.SilkS",
    "F.Mask",
    "B.Mask",
    "Dwgs.User",
    "Cmts.User",
    "Eco1.User",
    "Eco2.User",
    "Edge.Cuts",
    "Margin",
    "F.CrtYd",
    "B.CrtYd",
    "F.Fab",
    "B.Fab",
];

actions!(
    electrical_workbench,
    [
        /// Zooms in on the design.
        ZoomIn,
        /// Zooms out of the design.
        ZoomOut,
        /// Shows the whole design.
        ZoomToFit,
        /// Shows or hides the layers and properties of the design.
        TogglePanel,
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
    /// The version of the design that the drawing shows.
    drawing_version: Option<u64>,
    is_loading_drawing: bool,
    viewport: Option<Viewport>,
    canvas_bounds: Bounds<Pixels>,
    drag_position: Option<Point<Pixels>>,
    hidden_layers: Arc<BTreeSet<SharedString>>,
    is_panel_open: bool,
    selection: Vec<SharedString>,
    highlight: Option<Arc<Drawing>>,
    /// How far the highlight is from its items while they are dragged, in
    /// millimetres.
    highlight_offset: [f32; 2],
    /// Shows the selected item, when there is only one.
    inspector: Option<Result<Entity<Inspector>, SharedString>>,
    drag: Option<Drag>,
    press: Option<Point<Pixels>>,
    pointer: Option<Point<Pixels>>,
    /// Whether the last press ended a drag, and so is not a click.
    has_dragged: bool,
    board_grid: f32,
    notice: Option<Notice>,
    /// Keeps the file out of text editors while the design has changes.
    reservation: Option<LocalEditReservation>,
    selection_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    #[cfg(target_os = "macos")]
    canvas: Option<Result<crate::canvas::Canvas, SharedString>>,
    _load_drawing: Task<()>,
    _find_items: Task<()>,
    _load_selection: Task<()>,
    _connect: Task<()>,
    _session_events: Option<Subscription>,
    _inspector_events: Option<Subscription>,
    _project_events: Subscription,
}

/// What to do with the items under a point.
#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    Select { extend: bool },
    Drag,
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

/// The reply to Kelvin's `board_select_point` command.
#[derive(Deserialize)]
struct ItemsAtPoint {
    ids: Vec<SharedString>,
}

/// The color of each board layer. Its parts can differ in color: the largest has
/// the usual one, but text only counts on a layer that holds nothing else.
fn layer_colors(layers: &[Layer]) -> Vec<(SharedString, [f32; 4])> {
    let mut chosen: BTreeMap<&SharedString, ((bool, usize), [f32; 4])> = BTreeMap::new();
    for layer in layers.iter().filter(|layer| !layer.is_names) {
        let Some(name) = &layer.name else {
            continue;
        };
        let rank = (!layer.is_text, layer.shapes.len() + layer.corners.len());
        let current = chosen.entry(name).or_insert((rank, layer.color));
        if rank > current.0 {
            *current = (rank, layer.color);
        }
    }
    chosen
        .into_iter()
        .map(|(name, (_, color))| (name.clone(), color))
        .collect()
}

fn layer_order(name: &str) -> (usize, usize) {
    if name == "F.Cu" {
        return (0, 0);
    }
    if let Some(number) = name
        .strip_prefix("In")
        .and_then(|name| name.strip_suffix(".Cu"))
        .and_then(|number| number.parse().ok())
    {
        return (1, number);
    }
    if name == "B.Cu" {
        return (2, 0);
    }
    let known = LAYER_ORDER.iter().position(|layer| *layer == name);
    (3, known.unwrap_or(LAYER_ORDER.len()))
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
        let project_events = cx.subscribe(&project, Self::handle_project_event);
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
            drawing_version: None,
            is_loading_drawing: false,
            viewport: None,
            canvas_bounds: Bounds::default(),
            drag_position: None,
            hidden_layers: Arc::default(),
            is_panel_open: true,
            selection: Vec::new(),
            highlight: None,
            highlight_offset: [0.; 2],
            inspector: None,
            drag: None,
            press: None,
            pointer: None,
            has_dragged: false,
            board_grid: 0.25,
            notice: None,
            reservation: None,
            selection_menu: None,
            #[cfg(target_os = "macos")]
            canvas: None,
            _load_drawing: Task::ready(()),
            _find_items: Task::ready(()),
            _load_selection: Task::ready(()),
            _connect: Task::ready(()),
            _session_events: None,
            _inspector_events: None,
            _project_events: project_events,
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
            SessionEvent::StatusChanged | SessionEvent::StateChanged => {}
            SessionEvent::DesignChanged => {
                self.load_drawing(cx);
                self.load_selection(cx);
            }
        }
        if !self.is_dirty(cx) {
            self.reservation = None;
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
        let version = session.read(cx).design_version();
        // The engine answers in order, so asking again before it has drawn the
        // last version would only delay the edits that follow.
        if self.is_loading_drawing || self.drawing_version == Some(version) {
            return;
        }
        self.is_loading_drawing = true;
        let arguments = self.scene_arguments(page);
        let drawing = session.update(cx, |session, cx| {
            session.query_as::<Drawing>("scene", arguments, cx)
        });
        self._load_drawing = cx.spawn(async move |this, cx| {
            let drawing = drawing.await;
            if let Err(error) = this.update(cx, |this, cx| {
                this.is_loading_drawing = false;
                this.drawing_version = Some(version);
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
                this.load_drawing(cx);
                cx.notify();
            }) {
                log::debug!("the design closed before it was drawn: {error}");
            }
        });
    }

    fn is_board(&self) -> bool {
        self.abs_path
            .extension()
            .is_some_and(|extension| extension == "kicad_pcb")
    }

    fn scene_arguments(&self, page: Option<SharedString>) -> serde_json::Value {
        match page {
            _ if self.is_board() => json!({ "view": "board" }),
            Some(page) => json!({ "view": "schematic", "sheet": page }),
            None => json!({ "view": "schematic" }),
        }
    }

    fn handle_click(&mut self, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        if self.has_dragged || self.drag.is_some() {
            return;
        }
        let extend = event.modifiers().shift;
        self.find_items(event.position(), Purpose::Select { extend }, window, cx);
    }

    /// Finds the items under a point of the window.
    fn find_items(
        &mut self,
        click: Point<Pixels>,
        purpose: Purpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(viewport), Some(session), Some(drawing)) =
            (self.viewport, self.session.clone(), self.drawing.clone())
        else {
            return;
        };
        let position =
            viewport.position_at(click - self.canvas_bounds.origin, self.canvas_bounds.size);
        if !self.is_board() {
            let ids = drawing.sheet_items_at(position, CLICK_REACH / viewport.scale());
            // The items of a sheet rarely overlap, and the best match is clear.
            self.items_found(ids.into_iter().take(1).collect(), purpose, cx);
            return;
        }
        let point = position.map(|side| (side * NANOMETRES).round() as i64);
        let arguments = json!({
            "point": point,
            "pixel": NANOMETRES / viewport.scale(),
            "hidden_layers": *self.hidden_layers,
            "on_drag": purpose == Purpose::Drag,
        });
        self._find_items = cx.spawn_in(window, async move |this, cx| {
            let found = async {
                let found = session
                    .update(cx, |session, cx| {
                        session.query_as::<ItemsAtPoint>("board_select_point", arguments, cx)
                    })
                    .await?;
                if found.ids.len() < 2 || purpose == Purpose::Drag {
                    return anyhow::Ok((found.ids, Vec::new()));
                }
                let candidates = session.update(cx, |session, cx| {
                    let candidates = found.ids.iter().map(|id| {
                        session.query_as::<ItemProperties>(
                            "item_properties",
                            json!({ "id": id }),
                            cx,
                        )
                    });
                    futures::future::try_join_all(candidates.collect::<Vec<_>>())
                });
                let titles = candidates.await?;
                let titles = titles.iter().map(ItemProperties::title);
                Ok((Vec::new(), found.ids.into_iter().zip(titles).collect()))
            }
            .await;
            let shown = this.update_in(cx, |this, window, cx| match found {
                Ok((ids, candidates)) if candidates.is_empty() => {
                    this.items_found(ids, purpose, cx)
                }
                Ok((_, candidates)) => {
                    this.open_selection_menu(candidates, click, purpose, window, cx)
                }
                Err(error) => log::error!("could not select at a point: {error:#}"),
            });
            if let Err(error) = shown {
                log::debug!("the design closed before the selection: {error}");
            }
        });
    }

    fn items_found(&mut self, ids: Vec<SharedString>, purpose: Purpose, cx: &mut Context<Self>) {
        match purpose {
            Purpose::Select { extend } => self.select(ids, extend, cx),
            Purpose::Drag => self.drag_found(ids, cx),
        }
    }

    /// Lets the user choose between items that a click hits equally well.
    fn open_selection_menu(
        &mut self,
        candidates: Vec<(SharedString, String)>,
        position: Point<Pixels>,
        purpose: Purpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            for (id, title) in candidates {
                let this = this.clone();
                menu = menu.entry(title, None, move |_, cx| {
                    let selected = this.update(cx, |this, cx| {
                        this.items_found(vec![id.clone()], purpose, cx);
                    });
                    if let Err(error) = selected {
                        log::debug!("the design closed before the selection: {error}");
                    }
                });
            }
            menu
        });
        window.focus(&menu.focus_handle(cx), cx);
        let subscription =
            cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
                this.selection_menu = None;
                window.focus(&this.focus_handle, cx);
                cx.notify();
            });
        self.selection_menu = Some((menu, position, subscription));
        cx.notify();
    }

    fn select(&mut self, ids: Vec<SharedString>, extend: bool, cx: &mut Context<Self>) {
        if extend {
            for id in ids {
                match self.selection.iter().position(|selected| *selected == id) {
                    Some(index) => drop(self.selection.remove(index)),
                    None => self.selection.push(id),
                }
            }
        } else {
            self.selection = ids;
        }
        self.highlight_offset = [0.; 2];
        self.inspector = None;
        self.load_selection(cx);
    }

    /// Reads the outlines and the properties of the selected items.
    fn load_selection(&mut self, cx: &mut Context<Self>) {
        let session = self.session.clone().filter(|_| !self.selection.is_empty());
        let (Some(session), Some(document)) = (session, self.document(cx)) else {
            self.selection.clear();
            self.highlight = None;
            self.highlight_offset = [0.; 2];
            self.inspector = None;
            self._load_selection = Task::ready(());
            cx.notify();
            return;
        };
        let mut arguments = self.scene_arguments(document.pages.first().cloned());
        arguments["ids"] = json!(self.selection);
        let highlight = session.update(cx, |session, cx| {
            session.query_as::<Drawing>("scene", arguments, cx)
        });
        let properties = match self.selection.as_slice() {
            [id] => Some(session.update(cx, |session, cx| {
                session.query_as::<ItemProperties>("item_properties", json!({ "id": id }), cx)
            })),
            _ => None,
        };
        self._load_selection = cx.spawn(async move |this, cx| {
            let highlight = highlight.await;
            let shown = this.update(cx, |this, cx| {
                match highlight {
                    // An undo or a deletion can take the selected items away.
                    Ok(highlight) if highlight.content.is_none() && this.inspector.is_some() => {
                        this.select(Vec::new(), false, cx);
                    }
                    Ok(highlight) => {
                        this.highlight = Some(Arc::new(highlight.into_highlight()));
                        if this.drag.is_none() {
                            this.highlight_offset = [0.; 2];
                        }
                    }
                    Err(error) => {
                        log::error!("could not draw the selection: {error:#}");
                        this.highlight = None;
                    }
                }
                cx.notify();
            });
            // The properties can take longer than the outlines, which show
            // that the click arrived.
            let properties = match properties {
                Some(properties) => Some(properties.await),
                None => None,
            };
            let shown = shown.and_then(|()| {
                this.update(cx, |this, cx| {
                    this.inspect(properties, cx);
                    cx.notify();
                })
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its selection was read: {error}");
            }
        });
        cx.notify();
    }

    fn inspect(&mut self, properties: Option<Result<ItemProperties>>, cx: &mut Context<Self>) {
        self._inspector_events = None;
        self.inspector = properties.map(|properties| {
            let is_on_sheet = !self.is_board();
            let properties = properties.map_err(|error| format!("{error:#}"))?;
            let inspector = cx.new(|_| Inspector::new(properties, is_on_sheet));
            self._inspector_events = Some(cx.subscribe(&inspector, Self::handle_inspector_event));
            Ok(inspector)
        });
    }

    fn handle_inspector_event(
        &mut self,
        _: Entity<Inspector>,
        event: &InspectorEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            InspectorEvent::Set { property, value } => {
                let Some(id) = self.selection.first() else {
                    return;
                };
                let arguments = json!({ "id": id, "property": property, "value": value });
                self.change_design("item_set", arguments, cx);
            }
            InspectorEvent::Refused(reason) => {
                self.show_error(&anyhow::anyhow!("{reason}"), cx);
            }
            InspectorEvent::FinishedEditing => cx.notify(),
        }
    }

    fn toggle_layer(&mut self, name: SharedString, cx: &mut Context<Self>) {
        let hidden_layers = Arc::make_mut(&mut self.hidden_layers);
        if !hidden_layers.remove(&name) {
            hidden_layers.insert(name);
        }
        cx.notify();
    }

    fn toggle_panel(&mut self, _: &TogglePanel, _: &mut Window, cx: &mut Context<Self>) {
        self.is_panel_open = !self.is_panel_open;
        cx.notify();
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.handle_drag(event, window, cx) {
            return;
        }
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
                highlight: self.highlight.clone(),
                highlight_offset: self.highlight_offset,
                hidden_layers: self.hidden_layers.clone(),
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
            return self.render_loading("Drawing the design…");
        }
        let native_canvas = match self.native_canvas(window, cx) {
            Ok(native_canvas) => native_canvas,
            Err(error) => {
                return self.render_message("Could not draw this design", error, None, cx);
            }
        };
        let this = cx.entity();
        let canvas = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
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
                    .on_click(cx.listener(Self::handle_click))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(|this, event: &gpui::MouseDownEvent, _, _| {
                            this.drag_position = Some(event.position);
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event, _, cx| this.handle_press(event, cx)),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.handle_release(cx)),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.handle_release(cx)),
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
            .children(self.selection_menu.as_ref().map(|(menu, position, _)| {
                deferred(anchored().position(*position).child(menu.clone())).with_priority(1)
            }));
        v_flex()
            .size_full()
            .child(self.render_toolbar(cx))
            .children(self.render_notices(cx))
            .child(
                h_flex()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(canvas)
                    .when(self.is_panel_open, |view| view.child(self.render_panel(cx))),
            )
            .into_any_element()
    }

    fn render_panel(&self, cx: &Context<Self>) -> impl IntoElement {
        let mut panel = v_flex()
            .id("design-panel")
            .w(PANEL_WIDTH)
            .h_full()
            .flex_none()
            .p_2()
            .gap_1()
            .overflow_y_scroll()
            .border_l_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background);
        let title = match (self.selection.len(), &self.inspector) {
            (1, Some(Ok(inspector))) => inspector.read(cx).title(),
            (0 | 1, _) => "Properties".into(),
            (count, _) => format!("{count} items selected"),
        };
        panel = panel.child(Label::new(title));
        panel = match &self.inspector {
            Some(Ok(inspector)) => panel.child(inspector.clone()),
            Some(Err(error)) => panel.child(Label::new(error.clone()).color(Color::Error)),
            None if self.selection.is_empty() => panel.child(
                Label::new("Click an item to see its properties.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
            None => panel,
        };
        let layers = self.board_layers();
        panel.when(!layers.is_empty(), |panel| {
            panel
                .child(div().pt_3().child(Label::new("Layers")))
                .children(layers.into_iter().map(|(name, [red, green, blue, _])| {
                    let is_hidden = self.hidden_layers.contains(&name);
                    h_flex()
                        .id(SharedString::from(format!("layer-{name}")))
                        .w_full()
                        .gap_2()
                        .px_1()
                        .py_0p5()
                        .rounded_sm()
                        .hover(|row| row.bg(cx.theme().colors().element_hover))
                        .child(div().size_3().rounded_xs().bg(Rgba {
                            r: red,
                            g: green,
                            b: blue,
                            a: 1.,
                        }))
                        .child(
                            div().flex_1().child(
                                Label::new(name.clone())
                                    .size(LabelSize::Small)
                                    .when(is_hidden, |label| label.color(Color::Disabled)),
                            ),
                        )
                        .child(
                            Icon::new(if is_hidden {
                                IconName::EyeOff
                            } else {
                                IconName::Eye
                            })
                            .size(IconSize::Small)
                            .color(Color::Muted),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_layer(name.clone(), cx);
                        }))
                }))
        })
    }

    /// The layers that hold something, each with its color.
    fn board_layers(&self) -> Vec<(SharedString, [f32; 4])> {
        let Some(drawing) = &self.drawing else {
            return Vec::new();
        };
        let mut layers = layer_colors(&drawing.layers);
        layers.sort_by_key(|(name, _)| layer_order(name));
        layers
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
            .child(
                IconButton::new("toggle-panel", IconName::ListTree)
                    .icon_size(IconSize::Small)
                    .toggle_state(self.is_panel_open)
                    .tooltip(|_, cx| Tooltip::for_action("Layers and Properties", &TogglePanel, cx))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_panel(&TogglePanel, window, cx);
                    })),
            )
    }

    fn render_loading(&self, step: impl Into<SharedString>) -> AnyElement {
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
            .child(Headline::new(self.file_name.clone()).size(HeadlineSize::Small))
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
            return self.render_loading("Opening the project…");
        };
        let session = session.read(cx);
        match session.status() {
            EngineStatus::Starting => {
                self.render_loading(format!("Starting {}…", session.engine_name()))
            }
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
        Capability::ReadWrite
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        visit: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        let Some(session) = &self.session else {
            return;
        };
        let entry = self.project.read(cx).entry_for_path(&self.project_path, cx);
        let file = DesignFile {
            entry_id: entry.map(|entry| entry.id),
            project_path: self.project_path.clone(),
            is_dirty: self.is_dirty(cx),
        };
        visit(session.entity_id(), &file);
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.read(cx).has_unsaved_changes())
    }

    fn can_save(&self, cx: &App) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| *session.read(cx).status() == EngineStatus::Ready)
    }

    fn save(
        &mut self,
        options: SaveOptions,
        _: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.save_design(options, cx)
    }

    fn reload(
        &mut self,
        _: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        match &self.session {
            Some(session) => session.update(cx, |session, cx| session.discard_changes(cx)),
            None => Task::ready(Ok(())),
        }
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
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("DesignView");
        // Single letters are commands, except where a person types.
        key_context.add(if self.is_inspecting(cx) {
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
        self.edit_actions(view, cx)
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::zoom_to_fit))
            .on_action(cx.listener(Self::toggle_panel))
            .on_action(cx.listener(Self::cancel))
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
	(segment (start 15 12) (end 12 14) (width 0.2) (layer "F.Cu") (net 0) (uuid "00000000-0000-4000-8000-000000000002"))
	(segment (start 15 12) (end 18 14) (width 0.2) (layer "F.Cu") (net 0) (uuid "00000000-0000-4000-8000-000000000003"))
	(footprint "a:b" (layer "F.Cu") (uuid "00000000-0000-4000-8000-000000000004") (at 15 12)
		(pad "1" smd rect (at 0 0) (size 0.2 0.2) (layers "F.Cu") (uuid "00000000-0000-4000-8000-000000000005")))
	(gr_rect (start 10 6) (end 20 14) (stroke (width 0.05) (type solid)) (fill no) (layer "Edge.Cuts") (uuid "00000000-0000-4000-8000-000000000006"))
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

    #[test]
    fn test_layers_have_the_color_of_their_copper() {
        let layer = |name: &str, is_text, color, count| Layer {
            name: Some(name.to_string().into()),
            is_names: false,
            is_text,
            color: [color, 0., 0., 1.],
            shapes: 0..count,
            corners: 0..0,
        };
        let layers = [
            layer("F.Cu", false, 0.5, 10),
            layer("F.Cu", true, 1., 100),
            layer("F.Cu", false, 0.8, 20),
            layer("Cmts.User", true, 0.3, 5),
        ];
        assert_eq!(
            layer_colors(&layers),
            [
                ("Cmts.User".into(), [0.3, 0., 0., 1.]),
                ("F.Cu".into(), [0.8, 0., 0., 1.]),
            ]
        );
    }

    #[test]
    fn test_layers_are_ordered_as_in_kicad() {
        let mut layers = [
            "User.1",
            "F.SilkS",
            "B.Cu",
            "In10.Cu",
            "Edge.Cuts",
            "In2.Cu",
            "F.Cu",
        ];
        layers.sort_by_key(|name| layer_order(name));
        assert_eq!(
            layers,
            [
                "F.Cu",
                "In2.Cu",
                "In10.Cu",
                "B.Cu",
                "F.SilkS",
                "Edge.Cuts",
                "User.1"
            ]
        );
    }

    fn click_at(
        view: &Entity<DesignView>,
        cx: &mut VisualTestContext,
        position: Point<Pixels>,
        modifiers: Modifiers,
    ) {
        let event = ClickEvent::Mouse(gpui::MouseClickEvent {
            down: Default::default(),
            up: gpui::MouseUpEvent {
                position,
                modifiers,
                ..Default::default()
            },
        });
        view.update_in(cx, |view, window, cx| view.handle_click(&event, window, cx));
    }

    async fn open_untrusted_board(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        Entity<Project>,
        Entity<DesignView>,
        &mut VisualTestContext,
    ) {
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
        (folder, project, view, cx)
    }

    fn trust(project: &Entity<Project>, view: &Entity<DesignView>, cx: &mut VisualTestContext) {
        let worktree_id = view.read_with(cx, |view, _| view.project_path.worktree_id);
        cx.update(|_, cx| {
            let store = project.read(cx).worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .unwrap()
                .update(cx, |trust, cx| {
                    let worktree = PathTrust::Worktree(worktree_id);
                    trust.trust(&store, HashSet::from_iter([worktree]), cx);
                });
        });
        click_retry(cx);
        wait_until(view, cx, has_opened);
        // Test windows have no graphics card, so the canvas has no place here.
        wait_until(view, cx, |view, _| view.drawing.is_some());
        view.update(cx, |view, _| {
            let size = gpui::size(px(500.), px(500.));
            view.canvas_bounds = Bounds::new(gpui::point(px(100.), px(50.)), size);
            let extent = view.drawing.as_ref().unwrap().extent.unwrap();
            view.viewport = Some(Viewport::fitting(extent, size));
        });
    }

    /// Where a point of the board is in the window.
    fn on_screen(
        view: &Entity<DesignView>,
        cx: &mut VisualTestContext,
        [x, y]: [f32; 2],
    ) -> Point<Pixels> {
        view.read_with(cx, |view, _| {
            let viewport = view.viewport.unwrap();
            let [left, top] = viewport.origin(view.canvas_bounds.size);
            let offset = [x - left, y - top].map(|side| px(side * viewport.scale()));
            view.canvas_bounds.origin + gpui::point(offset[0], offset[1])
        })
    }

    #[gpui::test]
    async fn test_selects_items_and_restarts_a_killed_engine(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        let (_folder, project, view, cx) = open_untrusted_board(cx).await;
        view.read_with(cx, |view, _| {
            assert!(view.error.as_ref().unwrap().contains("restricted"));
            assert!(view.session.is_none());
        });

        trust(&project, &view, cx);
        let track = on_screen(&view, cx, [12., 10.]);
        click_at(&view, cx, track, Modifiers::default());
        wait_until(&view, cx, |view, _| view.inspector.is_some());
        view.read_with(cx, |view, cx| {
            assert_eq!(view.selection, ["00000000-0000-4000-8000-000000000001"]);
            let inspector = view.inspector.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(inspector.read(cx).title(), "Track");
            assert!(!view.highlight.as_ref().unwrap().shapes.is_empty());
            let layers = view.board_layers();
            let (_, [red, green, blue, _]) =
                layers.iter().find(|(name, _)| name == "F.Cu").unwrap();
            assert!(red > green && red > blue, "{layers:?}");
        });
        click_at(&view, cx, track, Modifiers::shift());
        wait_until(&view, cx, |view, _| view.selection.is_empty());

        click_at(&view, cx, track, Modifiers::default());
        wait_until(&view, cx, |view, _| !view.selection.is_empty());
        view.update(cx, |view, cx| view.toggle_layer("F.Cu".into(), cx));
        click_at(&view, cx, track, Modifiers::default());
        wait_until(&view, cx, |view, _| view.selection.is_empty());
        view.read_with(cx, |view, _| assert!(view.highlight.is_none()));

        // Two tracks end on the pad of a footprint, so the click is ambiguous.
        view.update(cx, |view, cx| view.toggle_layer("F.Cu".into(), cx));
        let pad = on_screen(&view, cx, [15., 12.]);
        click_at(&view, cx, pad, Modifiers::default());
        wait_until(&view, cx, |view, _| view.selection_menu.is_some());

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

    fn drag(
        view: &Entity<DesignView>,
        cx: &mut VisualTestContext,
        from: Point<Pixels>,
        to: Point<Pixels>,
    ) {
        let press = gpui::MouseDownEvent {
            position: from,
            ..Default::default()
        };
        view.update_in(cx, |view, _, cx| view.handle_press(&press, cx));
        let step = |position| MouseMoveEvent {
            position,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        };
        let first = from + (to - from) * 0.5;
        view.update_in(cx, |view, window, cx| {
            assert!(view.handle_drag(&step(first), window, cx));
        });
        // The engine finds the item under the press while the mouse moves on.
        wait_until(view, cx, |view, _| view.highlight.is_some());
        view.update_in(cx, |view, window, cx| {
            assert!(view.handle_drag(&step(to), window, cx));
            view.handle_release(cx);
        });
    }

    #[gpui::test]
    async fn test_edits_and_saves_a_board(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        let (folder, project, view, cx) = open_untrusted_board(cx).await;
        let board = folder.path().join("a.kicad_pcb");
        let saved = || std::fs::read_to_string(&board).unwrap();
        trust(&project, &view, cx);
        let undo_depth = |view: &DesignView, cx: &App| {
            let session = view.session.as_ref().unwrap().read(cx);
            session.state().undo_depth
        };

        let from = on_screen(&view, cx, [12., 10.]);
        let to = on_screen(&view, cx, [13.02, 8.]);
        drag(&view, cx, from, to);
        wait_until(&view, cx, |view, cx| {
            undo_depth(view, cx) == 1 && view.highlight_offset == [0.; 2]
        });
        view.read_with(cx, |view, cx| {
            assert!(view.is_dirty(cx));
            let content = view.highlight.as_ref().unwrap().content.unwrap();
            assert_eq!(content.middle(), [16., 8.]);
        });
        assert_eq!(saved(), BOARD);

        view.update_in(cx, |view, window, cx| view.undo(&editing::Undo, window, cx));
        wait_until(&view, cx, |view, cx| {
            undo_depth(view, cx) == 0
                && view.highlight.as_ref().unwrap().content.unwrap().middle() == [15., 10.]
        });
        // The engine counts an undo as a change, so the file may be saved needlessly
        // but never lost.
        view.read_with(cx, |view, cx| assert!(view.is_dirty(cx)));

        let set = InspectorEvent::Set {
            property: "Width".into(),
            value: json!(300_000),
        };
        wait_until(&view, cx, |view, _| view.inspector.is_some());
        view.update(cx, |view, cx| {
            let inspector = view.inspector.as_ref().unwrap().as_ref().unwrap().clone();
            view.handle_inspector_event(inspector, &set, cx);
        });
        wait_until(&view, cx, |view, cx| undo_depth(view, cx) == 1);
        let save = view.update_in(cx, |view, window, cx| {
            view.save(SaveOptions::default(), project.clone(), window, cx)
        });
        save.await.unwrap();
        view.read_with(cx, |view, cx| assert!(!view.is_dirty(cx)));
        let content = saved();
        assert!(content.contains("(width 0.3)"), "{content}");

        // Another program writes the file while there is unsaved work.
        view.update(cx, |view, cx| view.change_design("undo", json!({}), cx));
        wait_until(&view, cx, |view, cx| view.is_dirty(cx));
        let theirs = content.replace("(width 0.3)", "(width 0.45)");
        std::fs::write(&board, &theirs).unwrap();
        let save = view.update_in(cx, |view, window, cx| {
            view.save(SaveOptions::default(), project.clone(), window, cx)
        });
        assert!(save.await.is_err());
        assert_eq!(saved(), theirs);
        view.read_with(cx, |view, cx| {
            let session = view.session.as_ref().unwrap().read(cx);
            assert_eq!(session.state().changed_on_disk, ["a.kicad_pcb"]);
        });
        let reload = view.update_in(cx, |view, window, cx| {
            view.reload(project.clone(), window, cx)
        });
        reload.await.unwrap();
        view.read_with(cx, |view, cx| assert!(!view.is_dirty(cx)));
    }
}
