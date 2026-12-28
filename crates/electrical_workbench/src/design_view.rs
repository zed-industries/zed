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
    Bounds, ClickEvent, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, MouseButton,
    MouseMoveEvent, PinchEvent, Pixels, Point, Rgba, ScrollDelta, ScrollEvent, Size, Subscription,
    Task, actions, anchored, canvas, deferred,
};
use language::Capability;
use project::{Project, ProjectPath, trusted_worktrees::TrustedWorktrees};
use serde::Deserialize;
use serde_json::json;
use ui::{CommonAnimationExt as _, ContextMenu, Tooltip, prelude::*};
use workspace::{
    Item, ItemNavHistory,
    item::{ItemBufferKind, ItemEvent},
};

use crate::{
    drawing::Drawing,
    inspector::ItemProperties,
    viewport::{Viewport, middle},
};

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
    /// The revision of the drawing, or of the one that is being loaded.
    drawing_revision: Option<u64>,
    viewport: Option<Viewport>,
    canvas_bounds: Bounds<Pixels>,
    drag_position: Option<Point<Pixels>>,
    hidden_layers: Arc<BTreeSet<SharedString>>,
    is_panel_open: bool,
    selection: Vec<SharedString>,
    highlight: Option<Arc<Drawing>>,
    /// Those of the selected item, when there is only one.
    properties: Option<Result<ItemProperties, SharedString>>,
    selection_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    #[cfg(target_os = "macos")]
    canvas: Option<Result<crate::canvas::Canvas, SharedString>>,
    _load_drawing: Task<()>,
    _find_items: Task<()>,
    _load_selection: Task<()>,
    _connect: Task<()>,
    _session_events: Option<Subscription>,
}

/// The reply to Kelvin's `board_select_point` command.
#[derive(Deserialize)]
struct ItemsAtPoint {
    ids: Vec<SharedString>,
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
            hidden_layers: Arc::default(),
            is_panel_open: true,
            selection: Vec::new(),
            highlight: None,
            properties: None,
            selection_menu: None,
            #[cfg(target_os = "macos")]
            canvas: None,
            _load_drawing: Task::ready(()),
            _find_items: Task::ready(()),
            _load_selection: Task::ready(()),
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
            SessionEvent::DesignChanged => {
                self.load_drawing(cx);
                self.load_selection(cx);
            }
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
        let arguments = self.scene_arguments(page);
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
        let (Some(viewport), Some(session), Some(drawing)) =
            (self.viewport, self.session.clone(), self.drawing.clone())
        else {
            return;
        };
        let click = event.position();
        let position =
            viewport.position_at(click - self.canvas_bounds.origin, self.canvas_bounds.size);
        let extend = event.modifiers().shift;
        if !self.is_board() {
            let ids = drawing.sheet_items_at(position, CLICK_REACH / viewport.scale());
            // The items of a sheet rarely overlap, and the best match is clear.
            self.select(ids.into_iter().take(1).collect(), extend, cx);
            return;
        }
        let point = position.map(|side| (side * NANOMETRES).round() as i64);
        let arguments = json!({
            "point": point,
            "pixel": NANOMETRES / viewport.scale(),
            "hidden_layers": *self.hidden_layers,
        });
        self._find_items = cx.spawn_in(window, async move |this, cx| {
            let found = async {
                let found = session
                    .update(cx, |session, cx| {
                        session.query_as::<ItemsAtPoint>("board_select_point", arguments, cx)
                    })
                    .await?;
                if found.ids.len() < 2 {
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
                Ok((ids, candidates)) if candidates.is_empty() => this.select(ids, extend, cx),
                Ok((_, candidates)) => {
                    this.open_selection_menu(candidates, click, extend, window, cx)
                }
                Err(error) => log::error!("could not select at a point: {error:#}"),
            });
            if let Err(error) = shown {
                log::debug!("the design closed before the selection: {error}");
            }
        });
    }

    /// Lets the user choose between items that a click hits equally well.
    fn open_selection_menu(
        &mut self,
        candidates: Vec<(SharedString, String)>,
        position: Point<Pixels>,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
            for (id, title) in candidates {
                let this = this.clone();
                menu = menu.entry(title, None, move |_, cx| {
                    let selected = this.update(cx, |this, cx| {
                        this.select(vec![id.clone()], extend, cx);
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
        self.load_selection(cx);
    }

    fn clear_selection(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        self.select(Vec::new(), false, cx);
    }

    /// Reads the outlines and the properties of the selected items.
    fn load_selection(&mut self, cx: &mut Context<Self>) {
        let session = self.session.clone().filter(|_| !self.selection.is_empty());
        let (Some(session), Some(document)) = (session, self.document(cx)) else {
            self.selection.clear();
            self.highlight = None;
            self.properties = None;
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
                this.highlight = match highlight {
                    Ok(highlight) => Some(Arc::new(highlight.into_highlight())),
                    Err(error) => {
                        log::error!("could not draw the selection: {error:#}");
                        None
                    }
                };
                this.properties = None;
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
                    this.properties = properties
                        .map(|properties| properties.map_err(|error| format!("{error:#}").into()));
                    cx.notify();
                })
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its selection was read: {error}");
            }
        });
        cx.notify();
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
                highlight: self.highlight.clone(),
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
        h_flex()
            .size_full()
            .child(canvas)
            .when(self.is_panel_open, |view| view.child(self.render_panel(cx)))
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
        let title = match (self.selection.len(), &self.properties) {
            (1, Some(Ok(properties))) => properties.title(),
            (0 | 1, _) => "Properties".into(),
            (count, _) => format!("{count} items selected"),
        };
        panel = panel.child(Label::new(title));
        panel = match &self.properties {
            Some(Ok(properties)) => panel.child(properties.render(cx)),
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
        // The parts of a layer can differ in color. The largest has the usual one.
        let mut largest_parts: BTreeMap<&SharedString, (usize, [f32; 4])> = BTreeMap::new();
        for layer in drawing.layers.iter().filter(|layer| !layer.is_names) {
            let Some(name) = &layer.name else {
                continue;
            };
            let size = layer.shapes.len() + layer.corners.len();
            let largest = largest_parts.entry(name).or_insert((size, layer.color));
            if size > largest.0 {
                *largest = (size, layer.color);
            }
        }
        let mut layers: Vec<_> = largest_parts
            .into_iter()
            .map(|(name, (_, color))| (name.clone(), color))
            .collect();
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
            .on_action(cx.listener(Self::toggle_panel))
            .on_action(cx.listener(Self::clear_selection))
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

    #[gpui::test]
    async fn test_selects_items_and_restarts_a_killed_engine(cx: &mut TestAppContext) {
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

        // Test windows have no graphics card, so the canvas has no place here.
        wait_until(&view, cx, |view, _| view.drawing.is_some());
        let track = view.update(cx, |view, _| {
            let size = gpui::size(px(500.), px(500.));
            view.canvas_bounds = Bounds::new(gpui::point(px(100.), px(50.)), size);
            let extent = view.drawing.as_ref().unwrap().extent.unwrap();
            view.viewport = Some(Viewport::fitting(extent, size));
            view.canvas_bounds.center()
        });
        click_at(&view, cx, track, Modifiers::default());
        wait_until(&view, cx, |view, _| view.properties.is_some());
        view.read_with(cx, |view, _| {
            assert_eq!(view.selection, ["00000000-0000-4000-8000-000000000001"]);
            let properties = view.properties.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(properties.title(), "Track");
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
        let pad = view.read_with(cx, |view, _| {
            let viewport = view.viewport.unwrap();
            let [x, y] = viewport.origin(view.canvas_bounds.size);
            let offset = [15. - x, 12. - y].map(|side| px(side * viewport.scale()));
            view.canvas_bounds.origin + gpui::point(offset[0], offset[1])
        });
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
}
