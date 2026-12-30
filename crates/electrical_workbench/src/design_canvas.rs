use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::Result;
use engineering_engine::{DesignDocument, EngineSession, Problem, kelvin::Kelvin};
use engineering_workbench::{
    Design, DesignEvent, Discipline, Extent, MenuChoice, Tool, ToolButton, Viewport,
    WorkbenchCanvas, ZoomIn, ZoomOut, ZoomToFit, canvas_error, middle,
};
use gpui::{
    Bounds, ClickEvent, DismissEvent, Entity, FocusHandle, Focusable, MouseButton, MouseMoveEvent,
    PinchEvent, Pixels, Point, Rgba, ScrollDelta, ScrollEvent, Size, Subscription, Task, actions,
    anchored, canvas, deferred,
};
use serde::Deserialize;
use serde_json::{Value, json};
use ui::{ContextMenu, prelude::*};
use workspace::WorkbenchKind;

#[cfg(target_os = "macos")]
use crate::canvas_renderer::{DrawingRenderer, Frame};
#[cfg(target_os = "macos")]
use engineering_workbench::native_canvas::NativeCanvas;

use crate::{
    drawing::{Drawing, Layer},
    inspector::{Inspector, InspectorEvent, ItemProperties, ItemText},
};

mod authoring;
mod editing;
mod heat;
mod manufacturing;
mod net_rules;
mod routing;

pub(crate) use authoring::ChooseFootprint;
use authoring::{ActiveTool, OpenSearch};
use editing::Drag;
use heat::HeatView;
use manufacturing::Manufacturing;
use net_rules::NetRules;
use routing::Routing;

const ZOOM_STEP: f32 = 1.25;
/// How far a scroll has to go to zoom by a factor of e.
const SCROLL_PER_ZOOM: f32 = 300.;
const WHEEL_LINE: Pixels = px(20.);
/// How far from an item a click still hits it, in points, as in KiCad.
const CLICK_REACH: f32 = 5.;
const NANOMETRES: f32 = 1_000_000.;

/// What an empty board shows, in millimetres: the size of its A4 page.
const EMPTY_EXTENT: Extent = Extent {
    min: [0., 0.],
    max: [297., 210.],
};
/// The least zoom at which a problem is shown, in pixels per millimetre.
const PROBLEM_SCALE_ON_SHEET: f32 = 8.;
const PROBLEM_SCALE_ON_BOARD: f32 = 30.;
/// How far from the place of a problem its item can be, in millimetres.
const PROBLEM_REACH: f32 = 0.1;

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

/// The drawing area of a schematic or a board.
pub struct DesignCanvas {
    design: Entity<Design>,
    focus_handle: FocusHandle,
    drawing: Option<Arc<Drawing>>,
    viewport: Option<Viewport>,
    canvas_bounds: Bounds<Pixels>,
    drag_position: Option<Point<Pixels>>,
    hidden_layers: Arc<BTreeSet<SharedString>>,
    selection: Vec<SharedString>,
    highlight: Option<Arc<Drawing>>,
    /// How far the highlight is from its items while they are dragged, in
    /// millimetres.
    highlight_offset: [f32; 2],
    /// Shows the selected item, when there is only one.
    inspector: Option<Result<Entity<Inspector>, SharedString>>,
    drag: Option<Drag>,
    tool: Option<ActiveTool>,
    routing: Routing,
    manufacturing: Manufacturing,
    /// The widths and clearances of a board, which its panel edits.
    net_rules: Option<Entity<NetRules>>,
    /// The temperatures of a board, while they are shown.
    heat: Option<HeatView>,
    search: Option<OpenSearch>,
    /// Whether the next fitted view shows everything, not only the board.
    fits_content: bool,
    /// The place to show once there is a viewport.
    problem_place: Option<[f32; 2]>,
    press: Option<Point<Pixels>>,
    pointer: Option<Point<Pixels>>,
    /// Whether the last press ended a drag, and so is not a click.
    has_dragged: bool,
    board_grid: f32,
    selection_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    #[cfg(target_os = "macos")]
    canvas: NativeCanvas<DrawingRenderer>,
    /// Whether the solid model of the board is on its way.
    is_building_model: bool,
    _find_items: Task<()>,
    _load_selection: Task<()>,
    _inspector_events: Option<Subscription>,
    _design_events: Subscription,
}

/// What to do with the items under a point.
#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    Select { extend: bool },
    Drag,
}

/// The reply to Kelvin's `board_select_point` command.
#[derive(Deserialize)]
struct ItemsAtPoint {
    ids: Vec<SharedString>,
}

/// The color that KiCad gives a copper layer.
fn usual_copper_color(name: &str) -> Option<[f32; 4]> {
    let [red, green, blue] = match name {
        "F.Cu" => [200., 52., 52.],
        "B.Cu" => [77., 127., 196.],
        _ if name.ends_with(".Cu") => [127., 200., 127.],
        _ => return None,
    };
    Some([red / 255., green / 255., blue / 255., 1.])
}

/// The color of each board layer. Its parts can differ in color: the largest has
/// the usual one, but text only counts on a layer that holds nothing else, and
/// not on copper, where it is white.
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
        .map(|(name, ((is_drawn, _), color))| {
            let usual = usual_copper_color(name).filter(|_| !is_drawn);
            (name.clone(), usual.unwrap_or(color))
        })
        .collect()
}

pub(crate) fn layer_order(name: &str) -> (usize, usize) {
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

impl DesignCanvas {
    fn session(&self, cx: &App) -> Option<Entity<EngineSession>> {
        self.design.read(cx).session().cloned()
    }

    fn is_board(&self, cx: &App) -> bool {
        let path = self.design.read(cx).abs_path();
        path.extension()
            .is_some_and(|extension| extension == "kicad_pcb")
    }

    fn handle_click(&mut self, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        if self.tool.is_some() {
            self.click_tool(event.position(), cx);
            return;
        }
        if self.has_dragged || self.drag.is_some() {
            return;
        }
        let extend = event.modifiers().shift;
        self.probe_heat(event.position(), cx);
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
            (self.viewport, self.session(cx), self.drawing.clone())
        else {
            return;
        };
        let position =
            viewport.position_at(click - self.canvas_bounds.origin, self.canvas_bounds.size);
        if !self.is_board(cx) {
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
        let parts = self.heat.as_ref().map(HeatView::part_ids);
        self._find_items = cx.spawn_in(window, async move |this, cx| {
            let found = async {
                let mut found = session
                    .update(cx, |session, cx| {
                        session.query_as::<ItemsAtPoint>("board_select_point", arguments, cx)
                    })
                    .await?;
                if let Some(parts) = parts {
                    // A selected copper area would cover the temperatures.
                    found.ids.retain(|id| parts.contains(id));
                }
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
        let session = self.session(cx).filter(|_| !self.selection.is_empty());
        let document = self.design.read(cx).document(cx);
        let (Some(session), Some(document)) = (session, document) else {
            self.selection.clear();
            self.highlight = None;
            self.highlight_offset = [0.; 2];
            self.inspector = None;
            self._load_selection = Task::ready(());
            cx.notify();
            return;
        };
        let mut arguments = Self::scene_arguments(document);
        arguments["ids"] = json!(self.selection);
        let highlight = session.update(cx, |session, cx| {
            session.query_as::<Drawing>("scene", arguments, cx)
        });
        let is_on_sheet = !self.is_board(cx);
        let properties = match self.selection.as_slice() {
            [id] => Some(session.update(cx, |session, cx| {
                let arguments = json!({ "id": id });
                let properties =
                    session.query_as::<ItemProperties>("item_properties", arguments.clone(), cx);
                let item = session.query_as::<ItemText>("item", arguments, cx);
                cx.background_spawn(async move {
                    let mut properties = properties.await?;
                    if is_on_sheet {
                        properties.add_footprint(&item.await?);
                    }
                    Ok(properties)
                })
            })),
            _ => None,
        };
        self._load_selection = cx.spawn(async move |this, cx| {
            let highlight = highlight.await;
            let shown = this.update(cx, |this, cx| {
                match highlight {
                    // An undo or a deletion can take the selected items away.
                    Ok(highlight) if highlight.content.is_none() => {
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
        let is_on_sheet = !self.is_board(cx);
        self.inspector = properties.map(|properties| {
            let properties = properties.map_err(|error| format!("{error:#}"))?;
            let focus_handle = self.focus_handle.clone();
            let inspector = cx.new(|_| Inspector::new(properties, is_on_sheet, focus_handle));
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
                self.change("item_set", arguments, cx);
            }
            InspectorEvent::Refused(reason) => {
                let error = anyhow::anyhow!("{reason}");
                self.design
                    .update(cx, |design, cx| design.show_error(&error, cx));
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
        self.canvas.view(window, cx)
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
        let is_moved = self.canvas_bounds != bounds || self.viewport.is_none();
        self.canvas_bounds = bounds;
        let Some(drawing) = self.drawing.clone() else {
            return;
        };
        if is_moved && self.heat.is_some() {
            // The labels over the drawing are placed before it is painted.
            let this = cx.entity();
            window.on_next_frame(move |_, cx| this.update(cx, |_, cx| cx.notify()));
        }
        if self.viewport.is_none() {
            let extent = if std::mem::take(&mut self.fits_content) {
                drawing.content
            } else {
                drawing.extent
            };
            let extent = extent.unwrap_or(EMPTY_EXTENT);
            self.viewport = Some(Viewport::fitting(extent, bounds.size));
        }
        self.show_problem_place(cx);
        let Some(viewport) = self.viewport else {
            return;
        };
        #[cfg(target_os = "macos")]
        {
            let frame = Frame {
                drawing,
                heat: self.heat.as_ref().and_then(HeatView::picture),
                connections: self.shown_connections().filter(|_| self.heat.is_none()),
                highlight: self.highlight.clone(),
                highlight_offset: self.highlight_offset,
                hidden_layers: self.hidden_layers.clone(),
                viewport,
            };
            self.canvas.show(frame, bounds.size, window, cx);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (viewport, window, cx);
    }

    fn show_problem_place(&mut self, cx: &App) {
        let least_scale = if self.is_board(cx) {
            PROBLEM_SCALE_ON_BOARD
        } else {
            PROBLEM_SCALE_ON_SHEET
        };
        if let Some(viewport) = &mut self.viewport
            && let Some(place) = self.problem_place.take()
        {
            viewport.show(place, least_scale);
        }
    }

    fn render_hint(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        Some(
            div()
                .absolute()
                .top_2()
                .left_2()
                .px_2()
                .py_0p5()
                .elevation_2(cx)
                .child(Label::new(self.hint(cx)?).size(LabelSize::Small)),
        )
    }

    fn render_properties(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut panel = v_flex().w_full().gap_1();
        panel = panel.children(self.render_heat(cx));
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
        if self.heat.is_none() {
            if self.selection.is_empty() {
                panel = panel.children(self.net_rules.clone());
            }
            panel = panel.children(self.render_bill(cx));
            panel = panel.children(self.render_manufacturing(cx));
        }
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
}

impl WorkbenchCanvas for DesignCanvas {
    type Scene = Drawing;

    const DISCIPLINE: Discipline = Discipline {
        kind: WorkbenchKind::ElectricalCad,
        engine_for: |design, _| Ok((Arc::new(Kelvin::locate()), Kelvin::project_file(design)?)),
        reads_extension: |extension| extension.starts_with("kicad_"),
    };
    const NAME: &'static str = "DesignView";
    const PANEL_TITLE: &'static str = "Layers and Properties";

    fn new(design: Entity<Design>, focus_handle: FocusHandle, cx: &mut Context<Self>) -> Self {
        let design_events = cx.subscribe(&design, |this, _, event, cx| {
            if *event != DesignEvent::Changed {
                return;
            }
            if this.tool.is_some() {
                this.refresh_preview(cx);
            } else {
                this.load_selection(cx);
            }
        });
        Self {
            design,
            focus_handle,
            drawing: None,
            viewport: None,
            canvas_bounds: Bounds::default(),
            drag_position: None,
            hidden_layers: Arc::default(),
            selection: Vec::new(),
            highlight: None,
            highlight_offset: [0.; 2],
            inspector: None,
            drag: None,
            tool: None,
            routing: Routing::new(),
            manufacturing: Manufacturing::default(),
            net_rules: None,
            heat: None,
            search: None,
            fits_content: false,
            problem_place: None,
            press: None,
            pointer: None,
            has_dragged: false,
            board_grid: 0.25,
            selection_menu: None,
            #[cfg(target_os = "macos")]
            canvas: NativeCanvas::default(),
            is_building_model: false,
            _find_items: Task::ready(()),
            _load_selection: Task::ready(()),
            _inspector_events: None,
            _design_events: design_events,
        }
    }

    fn read_scene(scene: &[u8]) -> Result<Drawing> {
        Ok(serde_json::from_slice(scene)?)
    }

    fn scene_arguments(document: &DesignDocument) -> Value {
        if document.path.ends_with(".kicad_pcb") {
            return json!({ "view": "board" });
        }
        match document.pages.first() {
            Some(page) => json!({ "view": "schematic", "sheet": page }),
            None => json!({ "view": "schematic" }),
        }
    }

    fn show_scene(&mut self, scene: Arc<Drawing>, cx: &mut Context<Self>) {
        self.drawing = Some(scene);
        self.load_connections(cx);
        self.load_net_rules(cx);
        self.outdate_manufacturing();
        self.load_heat(cx);
        cx.notify();
    }

    fn register_actions(canvas: &Entity<Self>, view: Div, window: &Window) -> Div {
        let view = Self::edit_actions(canvas, view, window);
        let view = Self::routing_actions(canvas, view, window);
        Self::authoring_actions(canvas, view, window)
            .on_action(window.listener_for(canvas, Self::zoom_in))
            .on_action(window.listener_for(canvas, Self::zoom_out))
            .on_action(window.listener_for(canvas, Self::zoom_to_fit))
            .on_action(window.listener_for(canvas, Self::toggle_heat))
            .on_action(window.listener_for(canvas, Self::cancel))
    }

    fn tools(&self, cx: &Context<Self>) -> Vec<Tool> {
        let mut tools = self.authoring_tools(cx);
        if self.is_board(cx) {
            tools.extend(self.routing_tools(cx));
            tools.push(self.heat_tool());
        }
        tools.push(self.manufacturing_menu(cx));
        tools.push(Tool::Separator);
        tools.extend(self.edit_tools(cx));
        tools
    }

    fn render_panel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.render_properties(cx).into_any_element()
    }

    fn show_problem(&mut self, problem: &Problem, cx: &mut Context<Self>) {
        self.tool = None;
        self.problem_place = problem.position;
        self.show_problem_place(cx);
        let mut ids: Vec<_> = problem.items.iter().map(|item| item.id.clone()).collect();
        if !self.is_board(cx)
            && let (Some(drawing), Some(position)) = (&self.drawing, problem.position)
        {
            // The items can be pins, which are drawn as a part of their symbol.
            let here = drawing.sheet_items_at(position, PROBLEM_REACH);
            ids.retain(|id| drawing.has_sheet_item(id));
            if ids.is_empty() {
                ids.extend(here.into_iter().next());
            }
        }
        self.select(ids, false, cx);
    }

    fn is_typing(&self, cx: &App) -> bool {
        let is_editing_rules = |rules: &Entity<NetRules>| rules.read(cx).is_editing();
        if self.heat.as_ref().is_some_and(HeatView::is_editing) {
            return true;
        }
        if self.search.is_some() || self.net_rules.as_ref().is_some_and(is_editing_rules) {
            return true;
        }
        match &self.inspector {
            Some(Ok(inspector)) => inspector.read(cx).is_editing(),
            _ => false,
        }
    }
}

impl Render for DesignCanvas {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let native_canvas = match self.native_canvas(window, cx) {
            Ok(native_canvas) => native_canvas,
            Err(error) => return canvas_error(error),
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
            .children(self.render_heat_labels(cx))
            .children(self.render_hint(cx))
            .children(self.search.as_ref().map(|(search, _)| {
                deferred(
                    div()
                        .absolute()
                        .top_2()
                        .left_2()
                        .occlude()
                        .child(search.clone()),
                )
                .with_priority(1)
            }))
            .children(self.selection_menu.as_ref().map(|(menu, position, _)| {
                deferred(anchored().position(*position).child(menu.clone())).with_priority(1)
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use collections::HashSet;
    use engineering_engine::{EngineStatus, kelvin::BoardHouse};
    use engineering_workbench::WorkbenchView;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use project::{
        Project,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use workspace::{Item as _, MultiWorkspace, item::SaveOptions};

    use super::{
        authoring::DrawWire,
        routing::{Autoroute, PlaceVia},
    };
    use super::{
        authoring::{PlaceLabel, PlacePart, PlacedItem, Placement, ToolKind, UpdateFromSchematic},
        *,
    };
    use crate::drawing::LayerRole;

    type DesignView = WorkbenchView<DesignCanvas>;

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

    #[track_caller]
    fn wait_until(
        canvas: &Entity<DesignCanvas>,
        cx: &mut VisualTestContext,
        is_expected: impl Fn(&DesignCanvas, &App) -> bool,
    ) {
        for _ in 0..500 {
            cx.run_until_parked();
            if canvas.read_with(cx, |canvas, cx| is_expected(canvas, cx)) {
                return;
            }
            // The engine is a real process, so the test clock cannot stand in.
            std::thread::sleep(Duration::from_millis(20));
        }
        let caller = std::panic::Location::caller();
        canvas.read_with(cx, |canvas, cx| {
            let status = canvas
                .session(cx)
                .map(|session| session.read(cx).status().clone());
            let error = canvas.design.read(cx).error();
            let hint = canvas.hint(cx);
            let selection = &canvas.selection;
            panic!("the design stayed at {status:?}, error {error:?}, {hint:?}, {selection:?} at {caller}");
        });
    }

    fn has_opened(canvas: &DesignCanvas, cx: &App) -> bool {
        let design = canvas.design.read(cx);
        design.document(cx).is_some() && design.is_ready(cx)
    }

    #[test]
    fn test_layers_have_the_color_of_their_copper() {
        let layer = |name: &str, is_text, color, count| Layer {
            name: Some(name.to_string().into()),
            is_names: false,
            is_text,
            is_board_area: false,
            role: LayerRole::Usual,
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
        let [(_, unrouted)] = layer_colors(&layers[1..2]).try_into().unwrap();
        assert_eq!(Some(unrouted), usual_copper_color("F.Cu"));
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
        canvas: &Entity<DesignCanvas>,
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
        canvas.update_in(cx, |canvas, window, cx| {
            canvas.handle_click(&event, window, cx)
        });
    }

    async fn open_untrusted_board(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        Entity<Project>,
        Entity<DesignView>,
        &mut VisualTestContext,
    ) {
        open_untrusted(&[("a.kicad_pcb", BOARD)], cx).await
    }

    /// Opens the first of the files, which are all in one project.
    async fn open_untrusted<'a>(
        files: &[(&str, &str)],
        cx: &'a mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        Entity<Project>,
        Entity<DesignView>,
        &'a mut VisualTestContext,
    ) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap();
        for (name, content) in files {
            let file = root.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, content).unwrap();
        }
        let shown = root.join(files[0].0);
        std::fs::write(root.join("a.kicad_pro"), "{}").unwrap();

        let file_system = fs::RealFs::new(None, cx.executor());
        let project = Project::test_with_worktree_trust(file_system, [root.as_path()], cx).await;
        let project_path = project.read_with(cx, |project, cx| {
            project.project_path_for_absolute_path(&shown, cx).unwrap()
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let view =
                cx.new(|cx| DesignView::new(project.clone(), shown, project_path.clone(), cx));
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        (folder, project, view, cx)
    }

    fn trust(project: &Entity<Project>, canvas: &Entity<DesignCanvas>, cx: &mut VisualTestContext) {
        let worktree_id = canvas.read_with(cx, |canvas, cx| {
            canvas.design.read(cx).project_path().worktree_id
        });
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
        show(canvas, cx);
    }

    fn show(canvas: &Entity<DesignCanvas>, cx: &mut VisualTestContext) {
        wait_until(canvas, cx, has_opened);
        // Test windows have no graphics card, so the canvas has no place here.
        wait_until(canvas, cx, |canvas, _| canvas.drawing.is_some());
        canvas.update(cx, |canvas, _| {
            let size = gpui::size(px(500.), px(500.));
            canvas.canvas_bounds = Bounds::new(gpui::point(px(100.), px(50.)), size);
            let extent = canvas.drawing.as_ref().unwrap().extent;
            canvas.viewport = Some(Viewport::fitting(extent.unwrap_or(EMPTY_EXTENT), size));
        });
    }

    /// Where a point of the board is in the window.
    fn on_screen(
        canvas: &Entity<DesignCanvas>,
        cx: &mut VisualTestContext,
        [x, y]: [f32; 2],
    ) -> Point<Pixels> {
        canvas.read_with(cx, |canvas, _| {
            let viewport = canvas.viewport.unwrap();
            let [left, top] = viewport.origin(canvas.canvas_bounds.size);
            let offset = [x - left, y - top].map(|side| px(side * viewport.scale()));
            canvas.canvas_bounds.origin + gpui::point(offset[0], offset[1])
        })
    }

    #[gpui::test]
    async fn test_selects_items_and_restarts_a_killed_engine(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        let (_folder, project, view, cx) = open_untrusted_board(cx).await;
        let canvas = view.read_with(cx, |view, _| view.canvas().clone());
        canvas.read_with(cx, |canvas, cx| {
            let design = canvas.design.read(cx);
            assert!(design.error().unwrap().contains("restricted"));
            assert!(design.session().is_none());
        });

        trust(&project, &canvas, cx);
        let track = on_screen(&canvas, cx, [12., 10.]);
        click_at(&canvas, cx, track, Modifiers::default());
        wait_until(&canvas, cx, |canvas, _| canvas.inspector.is_some());
        canvas.read_with(cx, |canvas, cx| {
            assert_eq!(canvas.selection, ["00000000-0000-4000-8000-000000000001"]);
            let inspector = canvas.inspector.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(inspector.read(cx).title(), "Track");
            assert!(!canvas.highlight.as_ref().unwrap().shapes.is_empty());
            let layers = canvas.board_layers();
            let (_, [red, green, blue, _]) =
                layers.iter().find(|(name, _)| name == "F.Cu").unwrap();
            assert!(red > green && red > blue, "{layers:?}");
        });
        click_at(&canvas, cx, track, Modifiers::shift());
        wait_until(&canvas, cx, |canvas, _| canvas.selection.is_empty());

        click_at(&canvas, cx, track, Modifiers::default());
        wait_until(&canvas, cx, |canvas, _| !canvas.selection.is_empty());
        canvas.update(cx, |canvas, cx| canvas.toggle_layer("F.Cu".into(), cx));
        click_at(&canvas, cx, track, Modifiers::default());
        wait_until(&canvas, cx, |canvas, _| canvas.selection.is_empty());
        canvas.read_with(cx, |canvas, _| assert!(canvas.highlight.is_none()));

        // Two tracks end on the pad of a footprint, so the click is ambiguous.
        canvas.update(cx, |canvas, cx| canvas.toggle_layer("F.Cu".into(), cx));
        let pad = on_screen(&canvas, cx, [15., 12.]);
        click_at(&canvas, cx, pad, Modifiers::default());
        wait_until(&canvas, cx, |canvas, _| canvas.selection_menu.is_some());

        let session = canvas.read_with(cx, |canvas, cx| canvas.session(cx).unwrap());
        let process = session.read_with(cx, |session, _| session.process_id().unwrap());
        let killed = smol::process::Command::new("kill")
            .args(["-9", &process.to_string()])
            .status()
            .await
            .unwrap();
        assert!(killed.success());
        wait_until(&canvas, cx, |canvas, cx| {
            let session = canvas.session(cx).unwrap();
            let session = session.read(cx);
            matches!(session.status(), EngineStatus::Failed(_))
        });

        click_retry(cx);
        wait_until(&canvas, cx, has_opened);
        let restarted = session.read_with(cx, |session, _| session.process_id().unwrap());
        assert_ne!(process, restarted);
    }

    fn drag(
        canvas: &Entity<DesignCanvas>,
        cx: &mut VisualTestContext,
        from: Point<Pixels>,
        to: Point<Pixels>,
    ) {
        let press = gpui::MouseDownEvent {
            position: from,
            ..Default::default()
        };
        canvas.update_in(cx, |canvas, _, cx| canvas.handle_press(&press, cx));
        let step = |position| MouseMoveEvent {
            position,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        };
        let first = from + (to - from) * 0.5;
        canvas.update_in(cx, |canvas, window, cx| {
            assert!(canvas.handle_drag(&step(first), window, cx));
        });
        // The engine finds the item under the press while the mouse moves on.
        wait_until(canvas, cx, |canvas, _| canvas.highlight.is_some());
        canvas.update_in(cx, |canvas, window, cx| {
            assert!(canvas.handle_drag(&step(to), window, cx));
            canvas.handle_release(cx);
        });
    }

    #[gpui::test]
    async fn test_shows_how_warm_a_board_gets(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        let part = r#"(at 15 12)
		(property "Reference" "U1" (at 0 0) (layer "F.SilkS") (uuid "00000000-0000-4000-8000-000000000007"))"#;
        let board = BOARD.replace("(at 15 12)\n", &format!("{part}\n"));
        assert_ne!(board, BOARD);
        let opened = open_untrusted(&[("a.kicad_pcb", &board)], cx).await;
        let (folder, project, view, cx) = opened;
        let canvas = view.read_with(cx, |view, _| view.canvas().clone());
        trust(&project, &canvas, cx);
        let focus = canvas.read_with(cx, |canvas, _| canvas.focus_handle.clone());
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.run_until_parked();
        cx.dispatch_action(heat::ToggleHeat);
        wait_until(&canvas, cx, |canvas, cx| {
            canvas.heat.is_some()
                && canvas.hint(cx)
                    == Some("Add a part and its heat to see how warm the board gets.")
        });
        assert!(cx.debug_bounds("board-heat").is_some());

        let pad = "00000000-0000-4000-8000-000000000004";
        canvas.update(cx, |canvas, cx| canvas.select(vec![pad.into()], false, cx));
        wait_until(&canvas, cx, |canvas, _| canvas.inspector.is_some());
        canvas.update_in(cx, |canvas, window, cx| {
            canvas.add_heated_part("U1".into(), window, cx);
            assert!(canvas.is_typing(cx));
        });
        cx.run_until_parked();
        cx.simulate_input("50 mW");
        cx.dispatch_action(menu::Confirm);
        wait_until(&canvas, cx, |canvas, _| {
            let warm = canvas.heat.as_ref().and_then(HeatView::warm_parts);
            warm.is_some_and(|parts| parts.len() == 1 && parts[0].board[0] > 30.)
        });
        // Test windows cannot show what lies over the drawing.
        canvas.update(cx, |canvas, cx| {
            assert_eq!(canvas.render_heat_labels(cx).len(), 2);
        });
        let saved = std::fs::read_to_string(folder.path().join("a.board-heat")).unwrap();
        assert!(saved.contains("0.05"), "{saved}");
        assert_eq!(
            std::fs::read_to_string(folder.path().join("a.kicad_pcb")).unwrap(),
            board
        );

        let part = on_screen(&canvas, cx, [15., 12.]);
        let corner = on_screen(&canvas, cx, [10.6, 6.6]);
        let mut warmth = |position| {
            canvas.update(cx, |canvas, cx| {
                canvas.probe_heat(position, cx);
                canvas.heat.as_ref().unwrap().probed().unwrap()
            })
        };
        let (at_part, at_corner) = (warmth(part), warmth(corner));
        assert!(
            at_part > at_corner && at_corner > 25.,
            "{at_part} {at_corner}"
        );

        // A click measures the copper, and selects only parts.
        let track = on_screen(&canvas, cx, [12., 10.]);
        click_at(&canvas, cx, track, Modifiers::default());
        wait_until(&canvas, cx, |canvas, _| canvas.selection.is_empty());
        canvas.read_with(cx, |canvas, _| {
            assert!(canvas.heat.as_ref().unwrap().probed().is_some());
        });

        // An edit of the board leads to new temperatures.
        let warmest = canvas.read_with(cx, |canvas, _| {
            canvas.heat.as_ref().unwrap().warm_parts().unwrap()[0].board[0]
        });
        let models = |canvas: &DesignCanvas| canvas.heat.as_ref().unwrap().model_address();
        let before = canvas.read_with(cx, |canvas, _| models(canvas));
        let arguments = json!({
            "id": "00000000-0000-4000-8000-000000000002",
            "property": "Width",
            "value": 1_000_000,
        });
        canvas.update(cx, |canvas, cx| canvas.change("item_set", arguments, cx));
        wait_until(&canvas, cx, |canvas, _| {
            let heat = canvas.heat.as_ref().unwrap();
            models(canvas) != before
                && heat
                    .warm_parts()
                    .is_some_and(|parts| parts[0].board[0] < warmest)
        });

        cx.dispatch_action(heat::ToggleHeat);
        canvas.read_with(cx, |canvas, _| assert!(canvas.heat.is_none()));
    }

    #[gpui::test]
    async fn test_edits_and_saves_a_board(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        let (folder, project, view, cx) = open_untrusted_board(cx).await;
        let canvas = view.read_with(cx, |view, _| view.canvas().clone());
        let board = folder.path().join("a.kicad_pcb");
        let saved = || std::fs::read_to_string(&board).unwrap();
        trust(&project, &canvas, cx);
        let undo_depth = |canvas: &DesignCanvas, cx: &App| {
            let session = canvas.session(cx).unwrap();
            session.read(cx).state().undo_depth
        };

        let from = on_screen(&canvas, cx, [12., 10.]);
        let to = on_screen(&canvas, cx, [13.02, 8.]);
        drag(&canvas, cx, from, to);
        wait_until(&canvas, cx, |canvas, cx| {
            undo_depth(canvas, cx) == 1 && canvas.highlight_offset == [0.; 2]
        });
        canvas.read_with(cx, |canvas, cx| {
            assert!(canvas.design.read(cx).is_dirty(cx));
            let content = canvas.highlight.as_ref().unwrap().content.unwrap();
            assert_eq!(content.middle(), [16., 8.]);
        });
        assert_eq!(saved(), BOARD);

        let design = canvas.read_with(cx, |canvas, _| canvas.design.clone());
        design.update(cx, |design, cx| design.undo(cx));
        wait_until(&canvas, cx, |canvas, cx| {
            undo_depth(canvas, cx) == 0
                && canvas.highlight.as_ref().unwrap().content.unwrap().middle() == [15., 10.]
        });
        // The engine counts an undo as a change, so the file may be saved needlessly
        // but never lost.
        canvas.read_with(cx, |canvas, cx| {
            assert!(canvas.design.read(cx).is_dirty(cx))
        });

        let set = InspectorEvent::Set {
            property: "Width".into(),
            value: json!(300_000),
        };
        wait_until(&canvas, cx, |canvas, _| canvas.inspector.is_some());
        canvas.update(cx, |canvas, cx| {
            let inspector = canvas.inspector.as_ref().unwrap().as_ref().unwrap().clone();
            canvas.handle_inspector_event(inspector, &set, cx);
        });
        wait_until(&canvas, cx, |canvas, cx| undo_depth(canvas, cx) == 1);
        let save = view.update_in(cx, |view, window, cx| {
            view.save(SaveOptions::default(), project.clone(), window, cx)
        });
        save.await.unwrap();
        canvas.read_with(cx, |canvas, cx| {
            assert!(!canvas.design.read(cx).is_dirty(cx))
        });
        let content = saved();
        assert!(content.contains("(width 0.3)"), "{content}");

        // Another program writes the file while there is unsaved work.
        design.update(cx, |design, cx| design.undo(cx));
        wait_until(&canvas, cx, |canvas, cx| {
            canvas.design.read(cx).is_dirty(cx)
        });
        let theirs = content.replace("(width 0.3)", "(width 0.45)");
        std::fs::write(&board, &theirs).unwrap();
        let save = view.update_in(cx, |view, window, cx| {
            view.save(SaveOptions::default(), project.clone(), window, cx)
        });
        assert!(save.await.is_err());
        assert_eq!(saved(), theirs);
        canvas.read_with(cx, |canvas, cx| {
            let session = canvas.session(cx).unwrap();
            assert_eq!(session.read(cx).state().changed_on_disk, ["a.kicad_pcb"]);
        });
        let reload = view.update_in(cx, |view, window, cx| {
            view.reload(project.clone(), window, cx)
        });
        reload.await.unwrap();
        canvas.read_with(cx, |canvas, cx| {
            assert!(!canvas.design.read(cx).is_dirty(cx))
        });
    }

    #[gpui::test]
    async fn test_builds_a_solid_model_of_the_board(cx: &mut TestAppContext) {
        let needed = ["ZEE_KELVIN", "ZEE_SOLIDCRAFT"];
        if needed.iter().any(|name| std::env::var_os(name).is_none()) {
            eprintln!("skipped: needs ZEE_KELVIN and ZEE_SOLIDCRAFT");
            return;
        }
        let (folder, project, view, cx) = open_untrusted_board(cx).await;
        cx.update(|_, cx| mechanical_workbench::init(cx));
        let canvas = view.read_with(cx, |view, _| view.canvas().clone());
        trust(&project, &canvas, cx);
        // A board without an outline has no solid.
        let outline = json!({ "start": [0, 0], "end": [40_000_000, 30_000_000],
            "layer": "Edge.Cuts" });
        let design = canvas.read_with(cx, |canvas, _| canvas.design.clone());
        design
            .update(cx, |design, cx| {
                design.change("board_add_rectangle", outline, cx)
            })
            .detach();
        wait_until(&canvas, cx, |canvas, cx| {
            canvas.design.read(cx).is_dirty(cx)
        });
        let open = |cx: &mut VisualTestContext| {
            canvas.update_in(cx, |canvas, window, cx| {
                canvas.open_in_3d(&authoring::OpenIn3D, window, cx)
            })
        };
        open(cx);
        design.read_with(cx, |design, _| {
            assert!(design.notice_text().unwrap().starts_with("Save the design"));
        });
        let save = view.update_in(cx, |view, window, cx| {
            view.save(SaveOptions::default(), project.clone(), window, cx)
        });
        save.await.unwrap();

        let model = folder.path().join("a-3d.sc");
        assert!(!model.exists());
        open(cx);
        wait_until(&canvas, cx, |canvas, _| !canvas.is_building_model);
        design.read_with(cx, |design, _| {
            let notice = design.notice_text().unwrap();
            assert!(notice.starts_with("The 3D model is in a-3d.sc"), "{notice}");
        });
        assert!(model.exists());

        let step = folder.path().join("a.step");
        canvas.update_in(cx, |canvas, window, cx| {
            canvas.export_step(&authoring::ExportBoard, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(step.clone()));
        wait_until(&canvas, cx, |canvas, cx| {
            let notice = canvas.design.read(cx).notice_text();
            !canvas.is_building_model && notice.is_some_and(|it| it.starts_with("Exported"))
        });
        assert!(
            std::fs::read_to_string(&step)
                .unwrap()
                .starts_with("ISO-10303-21")
        );
    }

    const SHEET: &str = r#"(kicad_sch
	(version 20250114)
	(generator "eeschema")
	(generator_version "9.0")
	(uuid "00000000-0000-4000-8000-00000000000a")
	(paper "A4")
	(lib_symbols)
	(sheet_instances (path "/" (page "1")))
)
"#;
    const EMPTY_BOARD: &str = r#"(kicad_pcb
	(version 20241229)
	(generator "pcbnew")
	(generator_version "9.0")
	(general (thickness 1.6))
	(paper "A4")
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal) (5 "F.SilkS" user) (25 "Edge.Cuts" user) (31 "F.CrtYd" user) (35 "F.Fab" user))
	(net 0 "")
)
"#;
    const SYMBOLS: &str = r#"(kicad_symbol_lib
	(version 20241209)
	(generator "kicad_symbol_editor")
	(generator_version "9.0")
	(symbol "Resistor"
		(pin_numbers (hide yes))
		(in_bom yes)
		(on_board yes)
		(property "Reference" "R" (at 2 0 90) (effects (font (size 1.27 1.27))))
		(property "Value" "Resistor" (at 0 0 90) (effects (font (size 1.27 1.27))))
		(property "Footprint" "" (at 0 0 0) (effects (font (size 1.27 1.27)) (hide yes)))
		(property "ki_fp_filters" "R_*" (at 0 0 0) (effects (font (size 1.27 1.27)) (hide yes)))
		(symbol "Resistor_0_1"
			(rectangle (start -1.016 -2.54) (end 1.016 2.54) (stroke (width 0.254) (type default)) (fill (type none))))
		(symbol "Resistor_1_1"
			(pin passive line (at 0 3.81 270) (length 1.27) (name "~" (effects (font (size 1.27 1.27)))) (number "1" (effects (font (size 1.27 1.27)))))
			(pin passive line (at 0 -3.81 90) (length 1.27) (name "~" (effects (font (size 1.27 1.27)))) (number "2" (effects (font (size 1.27 1.27))))))
	)
)
"#;
    const SYMBOL_TABLE: &str = r#"(sym_lib_table (version 7)
	(lib (name "zee_test") (type "KiCad") (uri "${KIPRJMOD}/parts.kicad_sym") (options "") (descr "")))"#;
    const FOOTPRINT_TABLE: &str = r#"(fp_lib_table (version 7)
	(lib (name "zee_test") (type "KiCad") (uri "${KIPRJMOD}/parts.pretty") (options "") (descr "")))"#;
    const FOOTPRINT: &str = r#"(footprint "R_Small"
	(version 20241229)
	(generator "pcbnew")
	(layer "F.Cu")
	(property "Reference" "REF**" (at 0 -2 0) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
	(property "Value" "R_Small" (at 0 2 0) (layer "F.Fab") (effects (font (size 1 1) (thickness 0.15))))
	(attr smd)
	(pad "1" smd rect (at -1 0) (size 1 1) (layers "F.Cu"))
	(pad "2" smd rect (at 1 0) (size 1 1) (layers "F.Cu"))
)
"#;

    fn move_to(canvas: &Entity<DesignCanvas>, cx: &mut VisualTestContext, to: [f32; 2]) {
        let event = MouseMoveEvent {
            position: on_screen(canvas, cx, to),
            pressed_button: None,
            modifiers: Modifiers::default(),
        };
        canvas.update_in(cx, |canvas, window, cx| {
            canvas.handle_mouse_move(&event, window, cx)
        });
    }

    fn click(canvas: &Entity<DesignCanvas>, cx: &mut VisualTestContext, at: [f32; 2]) {
        let position = on_screen(canvas, cx, at);
        click_at(canvas, cx, position, Modifiers::default());
    }

    /// Types into the open search and takes the first result.
    fn choose(
        canvas: &Entity<DesignCanvas>,
        cx: &mut VisualTestContext,
        text: &str,
        expected: &str,
    ) {
        let search = canvas.read_with(cx, |canvas, _| canvas.search.as_ref().unwrap().0.clone());
        search.update_in(cx, |search, window, cx| search.set_query(text, window, cx));
        wait_until(canvas, cx, |_, cx| {
            let choice = search.read(cx).delegate.selected_choice();
            choice.is_some_and(|choice| choice.id == expected)
        });
        search.update_in(cx, |search, window, cx| {
            picker::PickerDelegate::confirm(&mut search.delegate, false, window, cx)
        });
        wait_until(canvas, cx, |canvas, _| canvas.search.is_none());
    }

    fn item_count(canvas: &DesignCanvas, cx: &App) -> usize {
        canvas.design.read(cx).document(cx).unwrap().item_count
    }

    /// Waits until the engine has the items and the canvas shows them.
    #[track_caller]
    fn wait_for_items(canvas: &Entity<DesignCanvas>, cx: &mut VisualTestContext, count: usize) {
        wait_until(canvas, cx, |canvas, cx| {
            let drawing = canvas.drawing.as_ref();
            item_count(canvas, cx) == count
                && drawing.is_some_and(|drawing| drawing.sheet_item_count() == count)
        });
    }

    #[gpui::test]
    async fn test_draws_a_circuit_and_brings_it_to_the_board(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        let files = [
            ("a.kicad_sch", SHEET),
            ("a.kicad_pcb", EMPTY_BOARD),
            ("parts.kicad_sym", SYMBOLS),
            ("parts.pretty/R_Small.kicad_mod", FOOTPRINT),
            ("sym-lib-table", SYMBOL_TABLE),
            ("fp-lib-table", FOOTPRINT_TABLE),
        ];
        let (folder, project, view, cx) = open_untrusted(&files, cx).await;
        let canvas = view.read_with(cx, |view, _| view.canvas().clone());
        trust(&project, &canvas, cx);

        canvas.update_in(cx, |canvas, window, cx| {
            canvas.place_part(&PlacePart, window, cx)
        });
        choose(&canvas, cx, "zee_test resistor", "zee_test:Resistor");
        let has_preview = |canvas: &DesignCanvas, _: &App| canvas.highlight.is_some();
        move_to(&canvas, cx, [50.8, 50.8]);
        wait_until(&canvas, cx, has_preview);
        canvas.read_with(cx, |canvas, cx| {
            assert_eq!(item_count(canvas, cx), 0);
            assert!(!canvas.design.read(cx).is_dirty(cx));
        });
        // The preview follows the mouse without the engine.
        move_to(&canvas, cx, [63.5, 50.8]);
        canvas.read_with(cx, |canvas, _| {
            assert!((canvas.highlight_offset[0] - 12.7).abs() < 0.001);
        });
        click(&canvas, cx, [50.8, 50.8]);
        wait_for_items(&canvas, cx, 1);
        click(&canvas, cx, [76.2, 50.8]);
        wait_for_items(&canvas, cx, 2);
        cx.dispatch_action(menu::Cancel);
        canvas.read_with(cx, |canvas, _| assert!(canvas.tool.is_none()));

        // From the top pin of one resistor over two corners to the other.
        canvas.update(cx, |canvas, cx| {
            canvas.start_tool(ToolKind::Wire(Vec::new()), cx)
        });
        for point in [[50.8, 46.99], [50.8, 38.1], [76.2, 38.1]] {
            click(&canvas, cx, point);
        }
        canvas.read_with(cx, |canvas, cx| assert_eq!(item_count(canvas, cx), 2));
        click(&canvas, cx, [76.2, 46.99]);
        wait_for_items(&canvas, cx, 5);
        canvas.update(cx, |canvas, cx| canvas.cancel_tool(cx));

        canvas.update_in(cx, |canvas, window, cx| {
            canvas.place_label(&PlaceLabel, window, cx)
        });
        choose(&canvas, cx, "SENSE", "SENSE");
        click(&canvas, cx, [63.5, 38.1]);
        wait_for_items(&canvas, cx, 6);

        let session = canvas.read_with(cx, |canvas, cx| canvas.session(cx).unwrap());
        let check = |cx: &mut VisualTestContext, document: &'static str| {
            session.update(cx, |session, cx| session.check(document.into(), cx))
        };
        let problems = check(cx, "a.kicad_sch").await.unwrap();
        let loose: Vec<_> = problems.iter().filter(|problem| problem.is_error).collect();
        assert_eq!(loose.len(), 2, "{problems:?}");
        assert!(loose[0].text.contains("not connected"), "{problems:?}");
        assert_eq!(loose[0].document.as_deref(), Some("a.kicad_sch"));
        canvas.update(cx, |canvas, cx| canvas.show_problem(loose[0], cx));
        wait_until(&canvas, cx, |canvas, cx| canvas.selected_part(cx).is_some());

        canvas.update(cx, |canvas, cx| {
            canvas.start_tool(ToolKind::Place(Placement::new(PlacedItem::NoConnect)), cx)
        });
        show(&canvas, cx);
        for pin in [[50.8, 54.61], [76.2, 54.61]] {
            click(&canvas, cx, pin);
        }
        wait_for_items(&canvas, cx, 8);
        canvas.update(cx, |canvas, cx| canvas.cancel_tool(cx));
        let problems = check(cx, "a.kicad_sch").await.unwrap();
        assert!(
            problems.iter().all(|problem| !problem.is_error),
            "{problems:?}"
        );

        for (part, reference) in [([50.8, 50.8], "R1"), ([76.2, 50.8], "R2")] {
            click(&canvas, cx, [part[0] + 1.016, part[1]]);
            wait_until(&canvas, cx, |canvas, cx| {
                canvas.selected_part(cx).as_deref() == Some(reference)
            });
            show(&canvas, cx);
            let field = cx.debug_bounds("part-footprint").unwrap().center();
            cx.simulate_click(field, Modifiers::default());
            wait_until(&canvas, cx, |canvas, _| canvas.search.is_some());
            choose(&canvas, cx, "R_Small", "zee_test:R_Small");
            wait_until(&canvas, cx, |canvas, cx| {
                let inspector = canvas
                    .inspector
                    .as_ref()
                    .and_then(|found| found.as_ref().ok());
                inspector.is_some_and(|inspector| {
                    inspector.read(cx).footprint() == Some("zee_test:R_Small")
                })
            });
        }

        let root = folder.path().canonicalize().unwrap();
        let board = view.update_in(cx, |_, _, cx| {
            let path = root.join("a.kicad_pcb");
            let project_path = project.read(cx).project_path_for_absolute_path(&path, cx);
            cx.new(|cx| DesignView::new(project.clone(), path, project_path.unwrap(), cx))
        });
        let board_canvas = board.read_with(cx, |board, _| board.canvas().clone());
        show(&board_canvas, cx);
        board_canvas.update_in(cx, |canvas, window, cx| {
            canvas.update_from_schematic(&UpdateFromSchematic, window, cx)
        });
        wait_until(&board_canvas, cx, |canvas, cx| {
            item_count(canvas, cx) == 2 && canvas.fits_content
        });
        show(&board_canvas, cx);
        board_canvas.update(cx, |canvas, cx| {
            canvas.start_tool(ToolKind::Outline(None), cx)
        });
        click(&board_canvas, cx, [0., 0.]);
        click(&board_canvas, cx, [40., 30.]);
        wait_until(&board_canvas, cx, |canvas, cx| item_count(canvas, cx) == 3);

        let save = view.update_in(cx, |view, window, cx| {
            view.save(SaveOptions::default(), project.clone(), window, cx)
        });
        save.await.unwrap();
        let saved = std::fs::read_to_string(root.join("a.kicad_pcb")).unwrap();
        assert_eq!(saved.matches("(footprint \"zee_test:R_Small\"").count(), 2);
        assert!(saved.matches("\"/SENSE\"").count() >= 2, "{saved}");

        // The board lists the parts of its schematic.
        board_canvas.update(cx, |canvas, cx| canvas.list_parts(cx));
        wait_until(&board_canvas, cx, |canvas, _| canvas.bill().is_some());
        board_canvas.read_with(cx, |canvas, _| {
            let bill = canvas.bill().unwrap();
            let count: usize = bill.lines.iter().map(|line| line.count).sum();
            assert_eq!(count, 2, "{bill:?}");
            let has_footprint =
                |line: &engineering_workbench::BillLine| line.details.contains(&"R_Small".into());
            assert!(bill.lines.iter().all(has_footprint), "{bill:?}");
        });
        board_canvas.update(cx, |canvas, cx| canvas.export_bill(cx));
        let list = std::fs::read_to_string(root.join("bom/a-electrical-bom.csv")).unwrap();
        assert!(
            list.contains("\"R1, R2\"") || list.contains(",R1,"),
            "{list}"
        );
    }

    const ROUTED_BOARD: &str = r#"(kicad_pcb (version 20240108) (generator "zee")
  (general (thickness 1.6)) (paper "A4")
  (layers (0 "F.Cu" signal) (31 "B.Cu" signal) (38 "B.Mask" user) (39 "F.Mask" user)
    (36 "B.SilkS" user) (37 "F.SilkS" user) (44 "Edge.Cuts" user))
  (net 0 "") (net 1 "/OUT") (net 2 "GND")
  (gr_rect (start 0 0) (end 40 30) (stroke (width 0.1) (type solid)) (fill none) (layer "Edge.Cuts")
    (uuid "00000000-0000-4000-8000-000000000009"))
  (footprint "zee:A" (layer "F.Cu") (uuid "00000000-0000-4000-8000-000000000001") (at 8 15)
    (property "Reference" "J1" (at 0 -8) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
    (pad "1" thru_hole circle (at 0 -5) (size 2 2) (drill 1) (layers "*.Cu" "*.Mask") (net 1 "/OUT")
      (uuid "00000000-0000-4000-8000-000000000002"))
    (pad "2" thru_hole circle (at 0 5) (size 2 2) (drill 1) (layers "*.Cu" "*.Mask") (net 2 "GND")
      (uuid "00000000-0000-4000-8000-000000000003")))
  (footprint "zee:A" (layer "F.Cu") (uuid "00000000-0000-4000-8000-000000000004") (at 32 15)
    (property "Reference" "J2" (at 0 -8) (layer "F.SilkS") (effects (font (size 1 1) (thickness 0.15))))
    (pad "1" thru_hole circle (at 0 -5) (size 2 2) (drill 1) (layers "*.Cu" "*.Mask") (net 1 "/OUT")
      (uuid "00000000-0000-4000-8000-000000000005"))
    (pad "2" thru_hole circle (at 0 5) (size 2 2) (drill 1) (layers "*.Cu" "*.Mask") (net 2 "GND")
      (uuid "00000000-0000-4000-8000-000000000006")))
)
"#;

    #[gpui::test]
    async fn test_routes_a_board_and_makes_its_fabrication_files(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        let (folder, project, view, cx) =
            open_untrusted(&[("a.kicad_pcb", ROUTED_BOARD)], cx).await;
        let canvas = view.read_with(cx, |view, _| view.canvas().clone());
        trust(&project, &canvas, cx);
        let has_open = |count| {
            move |canvas: &DesignCanvas, _: &App| canvas.routing.open_connections() == Some(count)
        };
        let is_routing = |canvas: &DesignCanvas| {
            let tool = canvas.tool.as_ref().map(|tool| &tool.kind);
            matches!(tool, Some(ToolKind::Route(route)) if route.is_started)
        };
        let shows_track_on = |layer: &'static str| {
            move |canvas: &DesignCanvas, _: &App| {
                let drawing = canvas.highlight.as_ref();
                drawing.is_some_and(|drawing| {
                    let mut layers = drawing.layers.iter();
                    layers.any(|it| it.name.as_deref() == Some(layer) && !it.shapes.is_empty())
                })
            }
        };
        wait_until(&canvas, cx, has_open(2));

        // By hand: on the front to the middle, through a via, and on the back.
        cx.dispatch_action(DrawWire);
        click(&canvas, cx, [8., 10.]);
        wait_until(&canvas, cx, |canvas, _| is_routing(canvas));
        move_to(&canvas, cx, [20., 10.]);
        wait_until(&canvas, cx, shows_track_on("F.Cu"));
        cx.dispatch_action(PlaceVia);
        click(&canvas, cx, [20., 10.]);
        move_to(&canvas, cx, [26., 10.]);
        // Quicker than the engine draws the track.
        click(&canvas, cx, [32., 10.]);
        wait_until(&canvas, cx, has_open(1));
        wait_until(&canvas, cx, |canvas, _| !is_routing(canvas));
        cx.dispatch_action(menu::Cancel);
        canvas.read_with(cx, |canvas, _| assert!(canvas.tool.is_none()));

        canvas.update(cx, |canvas, cx| {
            let area = ToolKind::Area {
                net: "GND".into(),
                corners: Vec::new(),
            };
            canvas.start_tool(area, cx)
        });
        for corner in [[1., 1.], [39., 1.], [39., 29.], [1., 29.], [1., 1.]] {
            click(&canvas, cx, corner);
        }
        wait_until(&canvas, cx, |canvas, _| canvas.tool.is_none());

        // Kelvin also reports on the copper area, which it fills again.
        cx.dispatch_action(Autoroute);
        wait_until(&canvas, cx, |canvas, cx| {
            has_open(0)(canvas, cx) && !canvas.routing.is_autorouting()
        });
        // What the autorouter did is checked without being asked.
        view.read_with(cx, |view, _| assert!(view.has_check()));
        canvas.read_with(cx, |canvas, cx| {
            let notice = canvas.design.read(cx).notice_text();
            assert!(
                notice.is_some_and(|text| text.contains("route")),
                "{notice:?}"
            );
        });

        // The width of all nets without a class of their own.
        let width = cx.debug_bounds("net-rule-0-0").unwrap().center();
        cx.simulate_click(width, Modifiers::default());
        cx.simulate_input("0.35");
        cx.dispatch_action(menu::Confirm);

        // The files are made from the saved board only.
        canvas.update(cx, |canvas, cx| canvas.manufacture(BoardHouse::Jlcpcb, cx));
        canvas.read_with(cx, |canvas, cx| {
            assert!(canvas.design.read(cx).is_dirty(cx));
            assert!(canvas.manufactured().is_none());
        });
        let save = view.update_in(cx, |view, window, cx| {
            view.save(SaveOptions::default(), project.clone(), window, cx)
        });
        save.await.unwrap();
        let saved = std::fs::read_to_string(folder.path().join("a.kicad_pcb")).unwrap();
        assert_eq!(saved.matches("(via").count(), 1, "{saved}");
        for layer in ["F.Cu", "B.Cu"] {
            let track = format!("(layer \"{layer}\")");
            assert!(saved.matches(&track).count() > 0, "{saved}");
        }
        assert!(saved.contains("(filled_polygon"), "{saved}");
        let rules = std::fs::read_to_string(folder.path().join("a.kicad_pro")).unwrap();
        assert!(rules.contains("\"track_width\": 0.35"), "{rules}");

        canvas.update(cx, |canvas, cx| canvas.manufacture(BoardHouse::Jlcpcb, cx));
        wait_until(&canvas, cx, |canvas, _| canvas.manufactured().is_some());
        canvas.read_with(cx, |canvas, _| {
            let (passed, files) = canvas.manufactured().unwrap();
            assert!(passed > 0);
            assert!(files.join("a-jlcpcb-gerbers.zip").is_file(), "{files:?}");
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("manufacturing").is_some());

        let design = canvas.read_with(cx, |canvas, _| canvas.design.clone());
        design.update(cx, |design, cx| design.undo(cx));
        wait_until(&canvas, cx, |canvas, _| canvas.manufactured().is_none());
    }
}
