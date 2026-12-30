use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use engineering_engine::{
    DesignDocument, EngineSession, HistoryStep,
    solidcraft::{SolidCraft, is_step, is_step_extension},
};
use engineering_workbench::{
    Design, DesignEvent, Discipline, FieldEditor, MenuChoice, PlacedMenu, Redo, Tool, ToolButton,
    Undo, ViewCube, WorkbenchCanvas, ZoomIn, ZoomOut, ZoomToFit,
    camera::{Camera, Extent, Plane, Segment, add, scaled},
    canvas_error, grid_step, render_view_cube,
};
#[cfg(target_os = "macos")]
use engineering_workbench::{
    depth_canvas::{Lines, color},
    native_canvas::NativeCanvas,
};
use gpui::{
    Bounds, Entity, FocusHandle, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PinchEvent, Pixels, Point, ScrollDelta, ScrollEvent, Size, Subscription, Task, actions, canvas,
    point,
};
use serde::Deserialize;
use serde_json::{Value, json};
use ui::prelude::*;
use workspace::{CombineFiles, WorkbenchKind};

#[cfg(target_os = "macos")]
use crate::part_renderer::{Frame, Marks, PartRenderer, Shading};
use crate::{
    components::Components,
    drawing::{Drawing, Position, rounded},
    freeform::{Freeform, Sculpt},
    handles::Dragged,
    joints::Joints,
    layout,
    measurement::Measurement,
    motion::Studies,
    operations::{Tools, render_verdict},
    part::{Part, SketchCurve, segments_along},
    picking::plane_outline,
    section::Section,
    sheet_view::Sheets,
    snapping::Snap,
    step_inspector::{StepDetails, StepInspector, StepInspectorEvent},
    view_options::{Layer, ViewOptions},
};
#[cfg(target_os = "macos")]
use crate::{remarks::Remarks, renders::Renders, variants::Variants};

const ZOOM_STEP: f32 = 1.25;
/// How far a scroll has to go to zoom by a factor of e.
const SCROLL_PER_ZOOM: f32 = 300.;
const WHEEL_LINE: Pixels = px(20.);
/// How far the mouse moves before a press becomes a drag, in points.
pub(crate) const DRAG_THRESHOLD: f32 = 3.;
const GRID_LINES: i32 = 40;
/// How far the mark of a point reaches to each side, in pixels.
const POINT_MARK: f32 = 3.;
/// How much of what lies behind the area of a cut its color covers.
#[cfg(target_os = "macos")]
const REMOVAL_ALPHA: f32 = 0.35;
/// How near the pointer has to be to a point of the sketch to take it, in
/// pixels.
pub(crate) const SNAP: f32 = 8.;
/// What an empty design shows, in millimetres.
const EMPTY_EXTENT: Extent = Extent {
    min: [-50., -50., 0.],
    max: [50., 50., 0.],
};

actions!(
    mechanical_workbench,
    [
        /// Starts a sketch on the selected face, or else on the ground plane.
        Sketch,
        /// Draws rectangles in the sketch, from corner to corner.
        Rectangle,
        /// Ends the sketch.
        FinishSketch,
        /// Turns the last sketch into a solid.
        Extrude,
        /// Cuts the part open to look inside, or closes it again.
        ToggleSection,
        /// Searches the tools for parts and sketches.
        FindTool,
        /// Deletes the selected curves of the sketch or the selected step.
        DeleteSelection,
    ]
);

/// The drawing area of a part.
pub struct PartCanvas {
    /// What the colours tell. It is not kept, because it hides the real ones.
    pub(crate) shading: Shading,
    pub(crate) design: Entity<Design>,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) part: Option<Arc<Part>>,
    /// The version of the design that the part belongs to.
    pub(crate) scene_version: u64,
    /// An earlier step of the part, while its history is played.
    pub(crate) playback: Option<Arc<Part>>,
    pub(crate) camera: Option<Camera>,
    /// Where the view returns when the sketch ends.
    camera_before_sketch: Option<Camera>,
    pub(crate) bounds: Bounds<Pixels>,
    gesture: Option<Gesture>,
    pub(crate) tools: Tools,
    pub(crate) measurement: Measurement,
    pub(crate) item_menu: Option<PlacedMenu>,
    /// The sketch that was started on a face, so that its solid joins the body.
    pub(crate) sketch_on_body: Option<u64>,
    pub(crate) selected_step: Option<SharedString>,
    view_cube: ViewCube,
    pub(crate) section: Option<Section>,
    pub(crate) section_distance: Option<FieldEditor>,
    /// The part without what the section takes away.
    pub(crate) cut_part: Option<Arc<Part>>,
    /// The preview or the step that was cut last, and what is left of it.
    pub(crate) cut_shown: Option<[Arc<Part>; 2]>,
    pub(crate) dragged: Option<Dragged>,
    pub(crate) is_over_handle: bool,
    inspector: Option<Result<Entity<StepInspector>, SharedString>>,
    pub(crate) joints: Joints,
    pub(crate) variants: Variants,
    pub(crate) remarks: Remarks,
    pub(crate) components: Components,
    pub(crate) motion: Studies,
    pub(crate) sheets: Sheets,
    pub(crate) freeform: Freeform,
    pub(crate) renders: Renders,
    #[cfg(target_os = "macos")]
    canvas: NativeCanvas<PartRenderer>,
    pub(crate) _load_step: Task<()>,
    _inspector_events: Option<Subscription>,
    _design_events: Subscription,
    _view_events: Subscription,
}

struct Gesture {
    start: Point<Pixels>,
    last: Point<Pixels>,
    button: MouseButton,
    motion: Motion,
    has_moved: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Motion {
    Orbit,
    Pan,
}

/// The reply to SolidCraft's `view.pick` command.
#[derive(Deserialize)]
struct Picked {
    hits: Vec<Option<PickedFace>>,
}

#[derive(Deserialize)]
struct PickedFace {
    body: String,
    face: usize,
    point: [f64; 3],
}

fn snapped(position: Position, step: f32) -> Position {
    let step = f64::from(step);
    position.map(|side| rounded((side / step).round() * step))
}

impl PartCanvas {
    pub(crate) fn session(&self, cx: &App) -> Option<Entity<EngineSession>> {
        self.design.read(cx).session().cloned()
    }

    /// Why the engine refuses a command now, if it does.
    pub(crate) fn refusal(&self, command: &str, cx: &App) -> Option<SharedString> {
        let session = self.session(cx)?;
        let unavailable = &session.read(cx).state().unavailable;
        unavailable.get(command).cloned()
    }

    pub(crate) fn has_bodies(&self) -> bool {
        let part = self.part.as_ref();
        part.is_some_and(|part| !part.bodies.is_empty())
    }

    /// The part as it shows, without what a section takes away.
    pub(crate) fn seen_part(&self) -> Option<Arc<Part>> {
        self.cut_part.as_ref().or(self.part.as_ref()).cloned()
    }

    /// What is left of a part without its hidden layers and what a section takes
    /// away, unless that is all of it.
    fn cut_open(&self, part: &Part, cx: &App) -> Option<Arc<Part>> {
        let options = ViewOptions::of(cx);
        let hides = part.bodies.iter().any(|body| options.hides(body));
        let shown = hides.then(|| part.without(|body| options.hides(body)));
        match self.section.as_ref().filter(|_| !self.motion.is_shown()) {
            Some(section) => Some(Arc::new(section.cut(shown.as_ref().unwrap_or(part)))),
            None => shown.map(Arc::new),
        }
    }

    /// Takes the layers and the section into account again.
    pub(crate) fn reopen_part(&mut self, cx: &mut Context<Self>) {
        let part = self.part.as_ref();
        self.cut_part = part.and_then(|part| self.cut_open(part, cx));
        self.cut_shown = None;
        cx.notify();
    }

    /// What to draw: the part, or the preview or the step in its place.
    fn shown_part(&mut self, cx: &App) -> Option<Arc<Part>> {
        let sculpted = self.sculpted_part();
        let other = self.playback.as_ref().or(sculpted.as_ref());
        let other = other.or(self.tools.preview.as_ref());
        let Some(other) = other.cloned() else {
            return self.seen_part();
        };
        if let Some([whole, cut]) = &self.cut_shown
            && Arc::ptr_eq(whole, &other)
        {
            return Some(cut.clone());
        }
        let Some(cut) = self.cut_open(&other, cx) else {
            return Some(other);
        };
        self.cut_shown = Some([other, cut.clone()]);
        Some(cut)
    }

    pub(crate) fn active_plane(&self) -> Option<Plane> {
        let sketch = self.part.as_ref()?.active_sketch.as_ref()?;
        Some(sketch.plane)
    }

    pub(crate) fn change(&mut self, command: &str, arguments: Value, cx: &mut Context<Self>) {
        let changed = self
            .design
            .update(cx, |design, cx| design.change(command, arguments, cx));
        if !command.starts_with("markup.") {
            changed.detach();
            return;
        }
        // The design stays the same, so no new part brings the list along.
        cx.spawn(async move |this, cx| {
            changed.await;
            if let Err(error) = this.update(cx, |this, cx| this.load_remarks(cx)) {
                log::debug!("the design closed while a review changed: {error}");
            }
        })
        .detach();
    }

    pub(crate) fn start_sketch(&mut self, _: &Sketch, _: &mut Window, cx: &mut Context<Self>) {
        if self.refuses_on_sheet(cx) {
            return;
        }
        let Some(session) = self.session(cx) else {
            return;
        };
        let Some((point, is_flat)) = self.selected_face() else {
            let plane = self.selected_plane().unwrap_or_else(|| "XY".into());
            self.sketch_on(&plane, cx);
            return;
        };
        if !is_flat {
            self.design.update(cx, |design, cx| {
                design.show_notice("Select a flat face to sketch on.", cx)
            });
            return;
        }
        let Some(camera) = self.camera else {
            return;
        };
        // The engine numbers the faces in its own way, so it has to say which
        // one is under the point.
        let origin = add(point, camera.back());
        let direction = camera.back().map(|side| -side);
        let rays = json!({ "rays": [{ "origin": origin, "dir": direction }] });
        let picked = session.update(cx, |session, cx| {
            session.query_as::<Picked>("view.pick", rays, cx)
        });
        cx.spawn(async move |this, cx| {
            let created = async {
                let picked = picked.await?.hits.into_iter().flatten().next();
                let Some(face) = picked else {
                    anyhow::bail!("There is no face at the selected point.");
                };
                let arguments = json!({
                    "plane": { "face": face.point, "body": face.body, "index": face.face },
                    // The outline of the face would become part of the solid.
                    "project_edges": false,
                });
                let created = this.update(cx, |this, cx| {
                    this.design.update(cx, |design, cx| {
                        design.change("sketch.create", arguments, cx)
                    })
                })?;
                let created = created.await;
                this.update(cx, |this, _| {
                    this.sketch_on_body = created.and_then(|reply| reply["sketch"].as_u64());
                })
            }
            .await;
            if let Err(error) = created {
                let shown = this.update(cx, |this, cx| {
                    this.design
                        .update(cx, |design, cx| design.show_error(&error, cx))
                });
                if let Err(closed) = shown {
                    log::debug!("the design closed before its sketch started: {closed}");
                }
            }
        })
        .detach();
    }

    pub(crate) fn sketch_on(&mut self, plane: &str, cx: &mut Context<Self>) {
        self.sketch_on_body = None;
        self.change("sketch.create", json!({ "plane": plane }), cx);
    }

    fn toggle_rectangle(&mut self, _: &Rectangle, window: &mut Window, cx: &mut Context<Self>) {
        self.run_tool(layout::RECTANGLE, window, cx);
    }

    fn finish_sketch(&mut self, _: &FinishSketch, _: &mut Window, cx: &mut Context<Self>) {
        if self.active_plane().is_some() {
            self.change("sketch.finish", json!({}), cx);
        }
    }

    fn extrude(&mut self, _: &Extrude, window: &mut Window, cx: &mut Context<Self>) {
        self.run_tool(layout::EXTRUDE, window, cx);
    }

    /// Reads the numbers of the selected step.
    pub(crate) fn selected_history_step(&self, cx: &App) -> Option<HistoryStep> {
        let session = self.session(cx)?;
        let mut steps = session.read(cx).state().history.as_ref()?.steps.iter();
        let step = steps.find(|step| Some(&step.id) == self.selected_step.as_ref())?;
        Some(step.clone())
    }

    fn load_step(&mut self, cx: &mut Context<Self>) -> Task<()> {
        self.load_cage(cx);
        let id = self.selected_step.clone();
        let step = self.session(cx).zip(id).and_then(|(session, id)| {
            let session = session.read(cx);
            let steps = &session.state().history.as_ref()?.steps;
            // An undo can take the step away.
            steps.iter().any(|step| step.id == id).then_some(id)
        });
        let (Some(session), Some(id)) = (self.session(cx), step) else {
            self.selected_step = None;
            self.inspector = None;
            cx.notify();
            return Task::ready(());
        };
        let arguments = json!({ "feature": id.parse::<u64>().unwrap_or_default() });
        let details = session.update(cx, |session, cx| {
            session.query_as::<StepDetails>("timeline.inspect", arguments, cx)
        });
        cx.spawn(async move |this, cx| {
            let details = details.await;
            let shown = this.update(cx, |this, cx| {
                if this.selected_step.as_ref() != Some(&id) || this.is_typing(cx) {
                    return;
                }
                this._inspector_events = None;
                this.inspector = Some(match details {
                    Ok(details) => {
                        let inspector = cx.new(|_| StepInspector::new(details));
                        this._inspector_events =
                            Some(cx.subscribe(&inspector, Self::handle_inspector_event));
                        Ok(inspector)
                    }
                    Err(error) => Err(format!("{error:#}").into()),
                });
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its step was read: {error}");
            }
        })
    }

    pub(crate) fn set_parameter(&mut self, name: &str, expression: &str, cx: &mut Context<Self>) {
        let arguments = json!({ "name": name, "expression": expression });
        self.change("parameters.change", arguments, cx);
    }

    /// Opens a step in the panel, after it has taken what is being typed.
    pub(crate) fn show_step(&mut self, id: SharedString, cx: &mut Context<Self>) -> Task<()> {
        if let Some(Ok(inspector)) = self.inspector.take() {
            let edit = inspector.update(cx, |inspector, cx| inspector.take_edit(cx));
            if let Some((name, expression)) = edit {
                self.set_parameter(&name, &expression, cx);
            }
        }
        self.selected_step = Some(id);
        self.load_step(cx)
    }

    fn handle_inspector_event(
        &mut self,
        _: Entity<StepInspector>,
        event: &StepInspectorEvent,
        cx: &mut Context<Self>,
    ) {
        let step = self
            .selected_step
            .as_ref()
            .and_then(|step| step.parse::<u64>().ok());
        match event {
            StepInspectorEvent::SetParameter { name, expression } => {
                self.set_parameter(name, expression, cx);
            }
            StepInspectorEvent::SetOperation(operation) => {
                let arguments = json!({ "feature": step, "set": { "operation": operation } });
                self.change("timeline.edit", arguments, cx);
            }
            StepInspectorEvent::EditSketch => {
                self.change("sketch.edit", json!({ "sketch": step }), cx);
            }
            StepInspectorEvent::FinishedEditing => cx.notify(),
        }
    }

    pub(crate) fn is_playing(&self) -> bool {
        self.playback.is_some()
    }

    fn change_camera(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Camera, Size<Pixels>),
    ) {
        if let Some(camera) = &mut self.camera {
            change(camera, self.bounds.size);
            cx.notify();
        }
    }

    fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        if self.is_on_sheet() {
            self.zoom_sheet(factor, cx);
            return;
        }
        self.change_camera(cx, |camera, size| {
            camera.zoom(factor, point(size.width / 2., size.height / 2.), size)
        });
    }

    pub(crate) fn zoom_to_fit(&mut self, _: &ZoomToFit, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_on_sheet() {
            self.fit_sheet(cx);
            return;
        }
        let extent = self.part.as_ref().and_then(|part| part.extent());
        self.change_camera(cx, |camera, size| {
            camera.fit(extent.unwrap_or(EMPTY_EXTENT), size)
        });
    }

    fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_on_sheet() {
            self.cancel_on_sheet();
        } else if self.clear_cage_selection() || self.is_sculpting() {
            // Only the button drops a whole shape.
        } else if self.close_picture() {
            // The part is behind it.
        } else if !self.cancel_tool(window, cx) && !self.hide_motion(cx) {
            self.selected_step = None;
            self.inspector = None;
            self.load_cage(cx);
        }
        cx.notify();
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(WHEEL_LINE);
        let position = event.position - self.bounds.origin;
        // As on the board, a trackpad pans and a wheel zooms.
        let is_wheel = matches!(event.delta, ScrollDelta::Lines(_));
        self.change_camera(cx, |camera, size| {
            if is_wheel || event.modifiers.platform || event.modifiers.control {
                let factor = (delta.y.as_f32() / SCROLL_PER_ZOOM).exp();
                camera.zoom(factor, position, size);
            } else if event.modifiers.shift {
                camera.orbit(delta);
            } else {
                camera.pan(delta);
            }
        });
        cx.stop_propagation();
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        let position = event.position - self.bounds.origin;
        self.change_camera(cx, |camera, size| {
            camera.zoom(1. + event.delta, position, size)
        });
        cx.stop_propagation();
    }

    /// The point of the sketch near a point of the window, or else the nearest
    /// one of the grid.
    pub(crate) fn sketch_position(&self, position: Point<Pixels>) -> Option<Position> {
        let camera = self.camera?;
        let sketch = self.active_sketch()?;
        let ray = camera.ray(position - self.bounds.origin, self.bounds.size);
        let at = sketch.plane.crossed_by(ray)?.map(f64::from);
        if let Some(point) = sketch.point_near(at, (SNAP / camera.scale).into()) {
            return Some(point.at);
        }
        Some(match self.sketch_snap(position) {
            Some(snap) => {
                let exact = sketch.plane.position_of(snap.point);
                exact.map(|side| rounded(side.into()))
            }
            None => snapped(at, grid_step(camera.scale)),
        })
    }

    /// The exact place of the sketch or the part near a point of the window.
    pub(crate) fn sketch_snap(&self, position: Point<Pixels>) -> Option<Snap> {
        let camera = self.camera?;
        let ray = camera.ray(position - self.bounds.origin, self.bounds.size);
        let at = self.active_sketch()?.plane.crossed_by(ray)?.map(f64::from);
        self.part.as_ref()?.snap_in_sketch(at, SNAP / camera.scale)
    }

    fn handle_press(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if event.button == MouseButton::Left && self.tools.drawing.is_some() {
            self.press_drawing(event.position, cx);
            return;
        }
        if event.button == MouseButton::Left && self.press_handle(event.position, cx) {
            return;
        }
        if event.button == MouseButton::Left
            && !self.tools.is_in_use()
            && self.playback.is_none()
            && self.press_cage(event.position, event.modifiers.shift, cx)
        {
            return;
        }
        let is_orbit = (event.button != MouseButton::Middle) != event.modifiers.shift;
        self.gesture = Some(Gesture {
            start: event.position,
            last: event.position,
            button: event.button,
            motion: if is_orbit { Motion::Orbit } else { Motion::Pan },
            has_moved: false,
        });
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Another button still turns and moves the view.
        if self.move_drawing(event.position, cx) && self.gesture.is_none() {
            return;
        }
        if self.dragged.is_some() && event.pressed_button != Some(MouseButton::Left) {
            // The button was released outside the window.
            self.release_handle(cx);
        }
        if self.move_handle(event.position, cx) {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.release_cage(cx);
        } else if self.drag_cage(event.position, cx) {
            return;
        }
        let Some(gesture) = &mut self.gesture else {
            self.hover_handle(event.position, cx);
            self.hover_snap(event.position, cx);
            return;
        };
        if event.pressed_button != Some(gesture.button) {
            // The button was released outside the window.
            self.gesture = None;
            return;
        }
        let moved = event.position - gesture.start;
        if !gesture.has_moved && moved.x.as_f32().hypot(moved.y.as_f32()) < DRAG_THRESHOLD {
            return;
        }
        gesture.has_moved = true;
        let delta = event.position - gesture.last;
        gesture.last = event.position;
        let motion = gesture.motion;
        self.change_camera(cx, |camera, _| match motion {
            Motion::Orbit => camera.orbit(delta),
            Motion::Pan => camera.pan(delta),
        });
    }

    fn handle_release(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Left && (self.release_handle(cx) || self.release_cage(cx)) {
            return;
        }
        self.release_drawing(event.position, cx);
        if let Some(gesture) = self.gesture.take().filter(|gesture| !gesture.has_moved) {
            match gesture.button {
                // The parts are not where they seem to be.
                _ if self.motion.is_shown() => {}
                // The part itself waits until the shape is finished.
                MouseButton::Left if self.is_sculpting() => {
                    self.clear_cage_selection();
                }
                _ if self.is_sculpting() => {}
                MouseButton::Left => {
                    let is_selecting = !self.tools.is_in_use();
                    self.click_at(event.position, event.modifiers.shift, cx);
                    self.measure_selection(cx);
                    if is_selecting && event.click_count == 2 && self.has_selected_edge() {
                        self.open_item_menu(event.position, window, cx);
                    }
                }
                MouseButton::Right => {
                    self.open_item_menu(event.position, window, cx);
                    self.measure_selection(cx);
                }
                _ => {}
            }
        }
        cx.notify();
    }

    #[cfg(all(target_os = "macos", not(test)))]
    fn native_canvas(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<gpui::NativeView, SharedString> {
        self.canvas.view(window, cx)
    }

    /// Only the main thread can make a native view, and tests run on others.
    #[cfg(test)]
    fn native_canvas(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Result<gpui::Div, SharedString> {
        // Like a native view, it keeps the mouse from what is behind it.
        Ok(div().size_full().occlude())
    }

    #[cfg(not(any(target_os = "macos", test)))]
    fn native_canvas(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Result<gpui::Empty, SharedString> {
        Err("Zee draws designs only on macOS for now.".into())
    }

    fn paint_part(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.bounds = bounds;
        let Some(part) = self.shown_part(cx) else {
            return;
        };
        let camera = *self.camera.get_or_insert_with(|| {
            let mut camera = Camera::new();
            camera.fit(part.extent().unwrap_or(EMPTY_EXTENT), bounds.size);
            camera
        });
        #[cfg(target_os = "macos")]
        {
            let frame = self.frame(part, camera, cx);
            self.canvas.show(frame, bounds.size, window, cx);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (part, camera, window, cx);
    }

    #[cfg(target_os = "macos")]
    fn frame(&self, part: Arc<Part>, camera: Camera, cx: &App) -> Frame {
        let colors = cx.theme().colors();
        let accent = color(colors.text_accent);
        let mut lines = Vec::new();
        let is_empty = part.bodies.is_empty();
        let plane = part.active_sketch.as_ref().map(|sketch| sketch.plane);
        if let Some(plane) = plane.or(is_empty.then_some(Plane::GROUND)) {
            lines.extend(grid(plane, &camera, color(colors.border)));
        }
        let sketch_lines = |segments: Vec<Segment>, on_top| Lines {
            segments,
            color: accent,
            width: 2.,
            on_top,
        };
        // A little nearer, or else a face hides parts of the lines on it.
        let nearer = scaled(camera.back(), 2. / camera.scale);
        let nearer = |line: Segment| Segment {
            start: add(line.start, nearer),
            end: add(line.end, nearer),
        };
        for sketch in &part.sketches {
            lines.push(sketch_lines(sketch.segments().map(nearer).collect(), false));
        }
        if let Some(sketch) = &part.active_sketch {
            let mark = f64::from(POINT_MARK / camera.scale);
            let (helping, drawn): (Vec<_>, Vec<_>) = sketch
                .curves
                .iter()
                .partition(|curve| curve.is_construction);
            let along = |curves: Vec<&SketchCurve>| -> Vec<Segment> {
                let segments = curves.into_iter();
                segments
                    .flat_map(|curve| segments_along(sketch.plane, &curve.points))
                    .collect()
            };
            let points = sketch.points.iter().flat_map(|point| {
                let [x, y] = point.at;
                segments_along(sketch.plane, &[[x - mark, y], [x + mark, y]])
                    .into_iter()
                    .chain(segments_along(
                        sketch.plane,
                        &[[x, y - mark], [x, y + mark]],
                    ))
            });
            lines.push(sketch_lines(
                along(drawn).into_iter().chain(points).collect(),
                true,
            ));
            lines.push(Lines {
                color: color(colors.text_muted),
                width: 1.,
                ..sketch_lines(along(helping), true)
            });
        }
        let is_playing = self.playback.is_some() || self.motion.is_shown();
        let removed = self.tools.removed.clone().filter(|_| !is_playing);
        let removal = color(cx.theme().status().error);
        if let Some(removed) = &removed {
            lines.push(Lines {
                segments: removed.edges.clone(),
                color: removal,
                width: 1.5,
                on_top: true,
            });
        }
        let mut selected_faces = Vec::new();
        if !is_playing {
            lines.push(sketch_lines(self.drafts(), true));
            if let Some(original) = &self.part {
                let size = original.plane_size();
                let planes = original.planes.iter();
                lines.push(Lines {
                    segments: planes
                        .flat_map(|named| plane_outline(named.plane, size))
                        .collect(),
                    color: color(colors.text_muted),
                    width: 1.,
                    on_top: false,
                });
            }
            let (faces, mut outlines) = self.highlights(cx);
            if let Some(section) = &self.section {
                outlines = section.cut_lines(&outlines);
            }
            lines.push(Lines {
                width: 3.,
                ..sketch_lines(outlines, true)
            });
            if self.tools.preview.is_none() {
                selected_faces = faces;
            }
            let [cage, points, picked] = self.cage_marks(&camera);
            let muted = color(colors.text_muted);
            for (segments, color, width) in [
                (cage, muted, 1.),
                (points, color(colors.text), 1.5),
                (picked, accent, 3.),
            ] {
                lines.push(Lines {
                    color,
                    width,
                    ..sketch_lines(segments, true)
                });
            }
            let arrows = self.handles(cx).into_iter();
            let width = if self.is_on_handle() { 6. } else { 4. };
            lines.push(Lines {
                width,
                ..sketch_lines(arrows.flat_map(|it| it.arrow(&camera)).collect(), true)
            });
        }
        lines.push(Lines {
            segments: part.cut_edges.iter().copied().map(nearer).collect(),
            color: color(colors.text),
            width: 2.,
            on_top: false,
        });
        lines.retain(|lines| !lines.segments.is_empty());
        let options = ViewOptions::of(cx);
        let outlined = part.bodies.iter().map(|body| options.shows_outline(body));
        let outlined = outlined.collect();
        let placements = self.motion_of(&part);
        let marks = Lines {
            segments: self.report_marks(&camera),
            color: color(cx.theme().status().warning),
            width: 3.,
            on_top: true,
        };
        let snap = Lines {
            width: 2.,
            ..sketch_lines(self.snap_mark(&camera), true)
        };
        let trace = Lines {
            width: 2.,
            ..sketch_lines(self.motion_trace(), true)
        };
        let curves = Lines {
            width: 1.5,
            ..sketch_lines(self.report_curves(), true)
        };
        lines.extend(
            [marks, trace, curves, snap]
                .into_iter()
                .filter(|it| !it.segments.is_empty()),
        );
        let status = cx.theme().status();
        let bodies = self.colliding_bodies(&part);
        let overlap = Lines {
            segments: self.collision_outline(&part, &placements),
            color: color(colors.text),
            width: 3.,
            on_top: true,
        };
        lines.extend(Some(overlap).filter(|it| !it.segments.is_empty()));
        let marks = Marks {
            faces: self.report_faces(&part),
            face_color: color(status.warning),
            bodies,
            body_color: color(status.error),
            colored_faces: self.report_colors(&part),
        };
        Frame {
            marks,
            shading: self.shading,
            shows_pictures: options.shows(Layer::Pictures),
            outlined,
            placements,
            part,
            camera,
            background: color(colors.editor_background),
            edge_color: color(colors.text),
            selected_faces,
            selection_color: accent,
            removed,
            removal_color: [removal[0], removal[1], removal[2], REMOVAL_ALPHA],
            lines,
        }
    }

    /// What to do next, for a person who sees the workbench for the first time.
    fn hint(&self, cx: &App) -> Option<&'static str> {
        if self.is_reading_file(cx) {
            return Some("Reading the file… A board with many parts can take a minute.");
        }
        let part = self.part.as_ref().filter(|_| self.playback.is_none())?;
        if self.motion.is_shown() {
            return Some("The motion only shows here. Press Escape to put the parts back.");
        }
        if let Some(hint) = self.sculpt_hint() {
            return Some(hint);
        }
        if let Some(hint) = self.shading_hint() {
            return Some(hint);
        }
        if let Some(drawing) = &self.tools.drawing {
            return Some(if let Some(hint) = drawing.hint() {
                hint
            } else if drawing.is_open_ended() {
                "Click the points, then press Enter. Press Escape to stop."
            } else {
                "Click the points, or drag between two. Press Escape to stop drawing."
            });
        }
        match &part.active_sketch {
            Some(sketch) if sketch.curves.is_empty() => {
                Some("Choose a shape in the toolbar to draw in this sketch.")
            }
            Some(_) => Some("Choose Extrude to turn this sketch into a solid."),
            None if part.bodies.is_empty() && part.sketches.is_empty() => {
                Some("Choose Sketch to start a part.")
            }
            None if is_step(self.design.read(cx).abs_path()) => Some(
                "A STEP file holds only the shape. When you save changes, they go into a new part \
                 beside it.",
            ),
            None => None,
        }
    }

    fn render_labels(&self, cx: &Context<Self>) -> impl Iterator<Item = AnyElement> + use<> {
        let label = |text: SharedString| {
            div()
                .absolute()
                .px_2()
                .py_0p5()
                .elevation_2(cx)
                .child(Label::new(text).size(LabelSize::Small))
        };
        let corner = |content: AnyElement| {
            div()
                .absolute()
                .top_2()
                .left_2()
                .max_w(px(360.))
                .px_2()
                .py_0p5()
                .elevation_2(cx)
                .child(content)
                .into_any_element()
        };
        let verdict = self.report_verdict().or(self.collision_now());
        let hint = match verdict {
            Some(verdict) => Some(corner(render_verdict(verdict))),
            None => self
                .hint(cx)
                .map(|hint| label(hint.into()).top_2().left_2().into_any_element()),
        };
        let found = self.camera.into_iter().flat_map(|camera| {
            let size = self.bounds.size;
            let mut labels = self.report_labels();
            let snap = self.shown_snap();
            labels.extend(snap.map(|snap| (snap.title.into(), snap.point)));
            labels.extend(self.measured_labels());
            if self.playback.is_none() && ViewOptions::of(cx).shows(Layer::Remarks) {
                labels.extend(self.remark_labels());
            }
            let labels = labels.into_iter();
            labels.map(move |(text, at)| (text, camera.shown_at(at, size)))
        });
        let found: Vec<_> = found
            .map(|(text, place)| {
                label(text)
                    .left(place.x + px(10.))
                    .top(place.y + px(6.))
                    .into_any_element()
            })
            .collect();
        let size = self.tools.drawing.as_ref().and_then(Drawing::size);
        let size = size.map(|size| {
            let position = self.tools.pointer - self.bounds.origin;
            label(size.into())
                .left(position.x + px(14.))
                .top(position.y + px(14.))
                .into_any_element()
        });
        let dragged = self.dragged_size(cx).map(|(size, place)| {
            label(size.into())
                .left(place.x)
                .top(place.y)
                .into_any_element()
        });
        // The planes belong to the part and not to a step that is played.
        let named = self.part.as_ref().filter(|_| self.playback.is_none());
        let names = named
            .zip(self.camera)
            .into_iter()
            .flat_map(|(part, camera)| {
                let corner = part.plane_size() as f32;
                let size = self.bounds.size;
                part.planes.iter().map(move |named| {
                    let place = camera.shown_at(named.plane.point_at([-corner, corner]), size);
                    (named.name.clone(), place)
                })
            });
        let names: Vec<_> = names
            .map(|(name, place)| {
                div()
                    .absolute()
                    .left(place.x)
                    .top(place.y)
                    .child(Label::new(name).size(LabelSize::XSmall).color(Color::Muted))
                    .into_any_element()
            })
            .collect();
        let labels = hint.into_iter().chain(size).chain(dragged);
        labels.chain(names).chain(found)
    }
}

/// The lines around the middle of the canvas, with every tenth and the axes
/// standing out.
#[cfg(target_os = "macos")]
fn grid(plane: Plane, camera: &Camera, color: [f32; 4]) -> [Lines; 2] {
    let step = grid_step(camera.scale);
    let middle = plane.position_of(camera.target);
    let middle = middle.map(|side| (side / step).round() as i32);
    let reach = GRID_LINES as f32 * step;
    let mut fine = Vec::new();
    let mut strong = Vec::new();
    for offset in -GRID_LINES..=GRID_LINES {
        for axis in 0..2 {
            let line = middle[axis].saturating_add(offset);
            let along = middle[1 - axis] as f32 * step;
            let mut ends = [[line as f32 * step; 2]; 2];
            ends[0][1 - axis] = along - reach;
            ends[1][1 - axis] = along + reach;
            let segments = if line % 10 == 0 {
                &mut strong
            } else {
                &mut fine
            };
            segments.push(Segment {
                start: plane.point_at(ends[0]),
                end: plane.point_at(ends[1]),
            });
        }
    }
    let [red, green, blue, alpha] = color;
    let lines = |segments, alpha| Lines {
        segments,
        color: [red, green, blue, alpha],
        width: 1.,
        on_top: false,
    };
    [lines(fine, alpha * 0.4), lines(strong, alpha)]
}

impl WorkbenchCanvas for PartCanvas {
    type Scene = Part;

    const DISCIPLINE: Discipline = Discipline {
        kind: WorkbenchKind::MechanicalCad,
        engine_for: |design, folder| {
            let file = design.to_path_buf();
            Ok((
                Arc::new(SolidCraft::locate(file.clone()).within(folder)),
                file,
            ))
        },
        reads_extension: |extension| extension == "sc" || is_step_extension(extension),
    };
    const NAME: &'static str = "PartView";
    const PANEL_TITLE: &'static str = "Properties";
    const COMBINE: Option<CombineFiles> = Some(CombineFiles {
        title: "New Assembly",
        fits: crate::assembly::fits,
        offer: crate::assembly::combine,
    });

    fn new(design: Entity<Design>, focus_handle: FocusHandle, cx: &mut Context<Self>) -> Self {
        let design_events = cx.subscribe(&design, |this, _, event, cx| match event {
            DesignEvent::Changed => {
                this._load_step = this.load_step(cx);
                this.refresh_sheets(cx);
            }
            DesignEvent::FilesChanged if this.has_links() => this.load_links(cx),
            DesignEvent::FilesChanged | DesignEvent::Updated | DesignEvent::CheckNeeded => {}
        });
        Self {
            design,
            focus_handle,
            part: None,
            scene_version: 0,
            playback: None,
            camera: None,
            camera_before_sketch: None,
            bounds: Bounds::default(),
            gesture: None,
            tools: Tools::default(),
            measurement: Measurement::default(),
            item_menu: None,
            sketch_on_body: None,
            selected_step: None,
            view_cube: ViewCube::default(),
            section: None,
            section_distance: None,
            cut_part: None,
            cut_shown: None,
            dragged: None,
            is_over_handle: false,
            inspector: None,
            joints: Joints::default(),
            variants: Variants::default(),
            remarks: Remarks::default(),
            components: Components::default(),
            motion: Studies::default(),
            sheets: Sheets::default(),
            freeform: Freeform::default(),
            renders: Renders::default(),
            #[cfg(target_os = "macos")]
            canvas: NativeCanvas::default(),
            _load_step: Task::ready(()),
            _inspector_events: None,
            _design_events: design_events,
            shading: Shading::default(),
            _view_events: cx.observe_global::<ViewOptions>(|this, cx| {
                // The faces have other places in the list now.
                this.tools.selection.clear();
                this.reopen_part(cx);
            }),
        }
    }

    fn take_file(&mut self, file: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.offer_file(file, window, cx)
    }

    fn read_scene(scene: &[u8]) -> Result<Part> {
        Part::read(scene)
    }

    fn scene_arguments(_: &DesignDocument) -> Value {
        Value::Null
    }

    fn show_scene(&mut self, scene: Arc<Part>, cx: &mut Context<Self>) {
        let previous = self.active_plane();
        self.part = Some(scene);
        self.reopen_part(cx);
        self.scene_version = self
            .session(cx)
            .map_or(0, |session| session.read(cx).design_version());
        self.load_joints(cx);
        self.load_variants(cx);
        self.load_remarks(cx);
        self.load_shots(cx);
        self.refresh_tools(cx);
        self.measure_selection(cx);
        self.load_motion(cx);
        match (previous, self.active_plane()) {
            (None, Some(plane)) => {
                let before = self.camera;
                self.camera_before_sketch = before;
                let scale = before.map_or(Camera::new().scale, |camera| camera.scale);
                self.camera = Some(Camera::facing(plane, scale));
            }
            (Some(_), None) => {
                // Without a view from before, the next frame fits the part.
                self.camera = self.camera_before_sketch.take();
            }
            _ => {}
        }
        cx.notify();
    }

    fn show_playback(&mut self, scene: Option<Arc<Part>>, cx: &mut Context<Self>) {
        self.playback = scene;
        cx.notify();
    }

    fn register_actions(canvas: &Entity<Self>, view: Div, window: &Window) -> Div {
        view.on_action(window.listener_for(canvas, Self::start_sketch))
            .on_action(window.listener_for(canvas, Self::toggle_rectangle))
            .on_action(window.listener_for(canvas, Self::finish_sketch))
            .on_action(window.listener_for(canvas, Self::extrude))
            .on_action(window.listener_for(canvas, Self::run_tool_action))
            .on_action(window.listener_for(canvas, Self::use_sheet_tool))
            .on_action(window.listener_for(canvas, |this, action: &Sculpt, _, cx| {
                this.sculpt(action, cx)
            }))
            .on_action(window.listener_for(canvas, |this, _: &Undo, _, cx| {
                if !this.step_form_history(true, cx) {
                    cx.propagate();
                }
            }))
            .on_action(window.listener_for(canvas, |this, _: &Redo, _, cx| {
                if !this.step_form_history(false, cx) {
                    cx.propagate();
                }
            }))
            .on_action(window.listener_for(canvas, Self::confirm))
            .on_action(
                window.listener_for(canvas, |this, _: &ToggleSection, _, cx| {
                    this.toggle_section(cx)
                }),
            )
            .on_action(
                window.listener_for(canvas, |this, _: &FindTool, window, cx| {
                    this.find_tool(window, cx)
                }),
            )
            .on_action(
                window.listener_for(canvas, |this, _: &DeleteSelection, _, cx| {
                    this.delete_selection(cx)
                }),
            )
            .on_action(window.listener_for(canvas, |this, _: &ZoomIn, _, cx| {
                this.zoom_by(ZOOM_STEP, cx)
            }))
            .on_action(window.listener_for(canvas, |this, _: &ZoomOut, _, cx| {
                this.zoom_by(1. / ZOOM_STEP, cx)
            }))
            .on_action(window.listener_for(canvas, Self::zoom_to_fit))
            .on_action(window.listener_for(canvas, Self::cancel))
    }

    fn tools(&self, cx: &Context<Self>) -> Vec<Tool> {
        if self.is_on_sheet() {
            return self.sheet_toolbar(cx);
        }
        if self.is_sculpting() {
            return self.sculpt_toolbar(cx);
        }
        self.toolbar(cx)
    }

    fn tabs(&self, cx: &Context<Self>) -> Option<Vec<Tool>> {
        let has_groups = !self.is_on_sheet() && !self.is_sculpting();
        Some(
            has_groups
                .then(|| self.tool_groups(cx))
                .into_iter()
                .collect(),
        )
    }

    fn end_tools(&self, cx: &Context<Self>) -> Vec<Tool> {
        if self.is_sculpting() {
            return vec![self.view_menu(cx)];
        }
        let mut tools = self.drawing_tools(cx);
        if self.is_on_sheet() {
            return tools;
        }
        let find = ToolButton::new(
            "find-tool",
            IconName::MagnifyingGlass,
            "Find a Tool",
            FindTool,
        );
        let section = ToolButton::new(
            "section",
            IconName::SectionView,
            "Section View",
            ToggleSection,
        );
        tools.extend([
            Tool::Separator,
            self.export_menu(cx),
            self.view_menu(cx),
            Tool::Button(
                section
                    .active(self.section.is_some())
                    .unavailable((!self.has_bodies()).then_some("There is no body to cut")),
            ),
            Tool::Button(find.active(self.tools.search.is_some())),
        ]);
        tools
    }

    fn render_panel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Some(panel) = self.render_sheet_panel(cx) {
            return panel;
        }
        let section = self.render_section(cx).into_iter();
        let section: Vec<_> = section.chain(self.render_renders(cx)).collect();
        if let Some(tool) = self.render_tool(cx) {
            return v_flex()
                .w_full()
                .children(section)
                .child(tool)
                .into_any_element();
        }
        let cage = self.render_cage(cx);
        if self.is_sculpting() {
            return v_flex().w_full().children(cage).into_any_element();
        }
        let step = self.selected_history_step(cx).map(|step| step.name);
        let panel = v_flex()
            .w_full()
            .gap_1()
            .children(section)
            .children(cage)
            .children(step.map(Label::new));
        let panel = match &self.inspector {
            Some(Ok(inspector)) => panel.child(inspector.clone()),
            Some(Err(error)) => panel.child(Label::new(error.clone()).color(Color::Error)),
            None => panel.child(
                Label::new("Click a step of the history to change it.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
        };
        panel
            .children(self.render_measurement(cx))
            .children(self.render_dimensions(cx))
            .children(self.render_components(cx))
            .children(self.render_joints(cx))
            .children(self.render_variants(cx))
            .children(self.render_remarks(cx))
            .children(self.render_pictures(cx))
            .children(self.render_motion(cx))
            .into_any_element()
    }

    fn is_typing(&self, cx: &App) -> bool {
        let inspector = match &self.inspector {
            Some(Ok(inspector)) => inspector.read(cx).is_editing(),
            _ => false,
        };
        inspector
            || self.section_distance.is_some()
            || self.is_tool_typing(cx)
            || self.is_sheet_typing()
            || self.is_cage_typing()
            || self.motion.is_typing()
    }

    fn needs_panel(&self) -> bool {
        self.tools.needs_panel() || self.is_sculpting() || self.renders.is_open()
    }

    fn select_step(&mut self, step: &HistoryStep, cx: &mut Context<Self>) {
        self.close_drawing(cx);
        self._load_step = self.show_step(step.id.clone(), cx);
        cx.notify();
    }

    fn is_step_selected(&self, step: &HistoryStep) -> bool {
        self.selected_step.as_ref() == Some(&step.id)
    }

    fn step_choices(&self, step: &HistoryStep, cx: &mut Context<Self>) -> Vec<Vec<MenuChoice>> {
        self.choices_for_step(step, cx)
    }
}

impl Render for PartCanvas {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The history shows the part, also while a drawing is open.
        if self.playback.is_none()
            && let Some(sheet) = self.render_sheet(cx)
        {
            return sheet;
        }
        let native_canvas = match self.native_canvas(window, cx) {
            Ok(native_canvas) => native_canvas,
            Err(error) => return canvas_error(error),
        };
        let this = cx.entity();
        let mut input = div()
            .id("part-canvas")
            .absolute()
            .inset_0()
            .occlude()
            .on_scroll(cx.listener(Self::handle_scroll))
            .on_pinch(cx.listener(Self::handle_pinch))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .when(self.is_on_handle(), |input| input.cursor_grab());
        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            input = input
                .on_mouse_down(button, cx.listener(Self::handle_press))
                .on_mouse_up(
                    button,
                    cx.listener(|this, event: &MouseUpEvent, window, cx| {
                        this.handle_release(event, window, cx)
                    }),
                );
        }
        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(native_canvas)
            // The canvas would keep the mouse from this view, so an element in
            // front of it takes all input.
            .child(
                input.child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, _, window, cx| {
                            this.update(cx, |this, cx| this.paint_part(bounds, window, cx))
                        },
                    )
                    .size_full(),
                ),
            )
            .children(self.render_labels(cx))
            .child(div().absolute().top_2().right_2().child(render_view_cube(
                |this: &mut Self| (&mut this.view_cube, &mut this.camera),
                cx,
            )))
            .children(self.render_picture(cx))
            .children(self.item_menu.as_ref().map(PlacedMenu::render))
            .children(self.tools.search.as_ref().map(|(search, _)| {
                gpui::deferred(
                    div()
                        .absolute()
                        .top_2()
                        .right_2()
                        .occlude()
                        .child(search.clone()),
                )
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use collections::HashSet;
    use engineering_materials::Property;
    use engineering_workbench::camera::Vector;
    use engineering_workbench::{
        Materials, TogglePanel, TogglePlayback, Undo, WorkbenchView, open_material_library,
    };
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use project::{
        Project, ProjectPath,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use project_panel::ProjectPanel;
    use workspace::{Item as _, MultiWorkspace, Workspace, item::SaveOptions};

    use super::*;
    use crate::freeform::SculptEdit;
    use crate::{
        RunTool,
        layout::{Input, Kind},
        signature::CommandDetails,
    };

    /// Commands that Zee runs by itself, without a tool in the layout, and the
    /// section, which Zee cuts itself because the engine cuts only its own picture.
    /// The toolbar of the engine names the tools for drawings and not the
    /// commands that they run in the end, so those names stand here.
    const BUILT_IN: [&str; 51] = [
        "drawing.print",
        "drawing.view.break",
        // The panel for images starts these, and takes the shots one by one.
        "render.start",
        "render.batch",
        "render.compare",
        "render.lights.mute",
        "render.lights.solo",
        "view.render_dock",
        // Zee has no unfinished drag that the engine would have to settle first.
        "render.scene",
        "form.blend.export",
        // Zee plays the history itself.
        "timeline.play",
        "file.save_mesh",
        // The view menu shows and hides the marks of a review.
        "view.review",
        "config.table",
        "inspect.curvature_map",
        "inspect.environment_map",
        // The same as the tool `measure`.
        "inspect.measure",
        "inspect.colored_components",
        "inspect.draft",
        // The check for 3D printing colours the faces.
        "inspect.overhang",
        "inspect.zebra",
        "drawing.datum",
        "drawing.gdt",
        "drawing.leader",
        "drawing.revision",
        "drawing.revision_table",
        "motion.trace",
        "inspect.section",
        "sketch.create",
        "sketch.finish",
        "sketch.edit",
        "parameters.change",
        "timeline.edit",
        "timeline.inspect",
        "timeline.rollback",
        "component.activate",
        "component.list",
        "joint.drive",
        "joint.list",
        "file.export",
        "drawing.view.base.planned",
        "drawing.view.section.planned",
        "drawing.view.detail.planned",
        "drawing.dimension",
        "drawing.dimension.from_model.planned",
        "drawing.centre_mark",
        "drawing.centre_line",
        "drawing.note",
        "drawing.balloon",
        "drawing.parts_list",
        "drawing.export",
    ];

    struct TestPart<'a> {
        _folder: tempfile::TempDir,
        file: PathBuf,
        project: Entity<Project>,
        view: Entity<WorkbenchView<PartCanvas>>,
        canvas: Entity<PartCanvas>,
        cx: &'a mut VisualTestContext,
    }

    impl TestPart<'_> {
        /// Waits until the project knows of a file that was just written.
        fn wait_for_file(&mut self, file: &std::path::Path) -> ProjectPath {
            for _ in 0..500 {
                // The project collects changes for a moment before it reads them.
                self.cx.executor().advance_clock(Duration::from_millis(100));
                self.cx.run_until_parked();
                let path = self.project.read_with(self.cx, |project, cx| {
                    let path = project.project_path_for_absolute_path(file, cx)?;
                    project.entry_for_path(&path, cx).map(|_| path)
                });
                if let Some(path) = path {
                    return path;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("the project does not know {}", file.display());
        }

        fn wait_until(&mut self, what: &str, is_expected: impl Fn(&PartCanvas, &App) -> bool) {
            for _ in 0..500 {
                self.cx.run_until_parked();
                let canvas = &self.canvas;
                if canvas.read_with(self.cx, |canvas, cx| is_expected(canvas, cx)) {
                    return;
                }
                // The engine is a real process, so the test clock cannot stand in.
                std::thread::sleep(Duration::from_millis(20));
            }
            self.canvas.read_with(self.cx, |canvas, cx| {
                let status = canvas
                    .session(cx)
                    .map(|session| session.read(cx).status().clone());
                let design = canvas.design.read(cx);
                let (error, notice) = (design.error(), design.notice_text());
                panic!(
                    "waited in vain until {what}, at {status:?}, error {error:?}, notice {notice:?}"
                );
            });
        }

        fn act(&mut self, action: impl gpui::Action) {
            let focus = self
                .canvas
                .read_with(self.cx, |canvas, _| canvas.focus_handle.clone());
            self.cx.update(|window, cx| window.focus(&focus, cx));
            self.cx.run_until_parked();
            self.cx.dispatch_action(action);
        }

        /// Where a point of the sketch is in the window.
        fn on_screen(&mut self, [x, y]: [f32; 2]) -> Point<Pixels> {
            self.canvas.read_with(self.cx, |canvas, _| {
                let camera = canvas.camera.unwrap();
                let plane = canvas.active_plane().unwrap_or(Plane::GROUND);
                let target = plane.position_of(camera.target);
                let middle = canvas.bounds.center();
                middle
                    + point(
                        px((x - target[0]) * camera.scale),
                        px((target[1] - y) * camera.scale),
                    )
            })
        }

        fn drag_rectangle(&mut self, corners: [[f32; 2]; 2]) {
            self.act(Rectangle);
            let [from, to] = corners.map(|corner| self.on_screen(corner));
            let left = MouseButton::Left;
            self.cx
                .simulate_mouse_down(from, left, Modifiers::default());
            self.cx.simulate_mouse_move(to, left, Modifiers::default());
            self.cx.simulate_mouse_up(to, left, Modifiers::default());
            self.wait_until("the rectangle is drawn", |canvas, _| {
                let sketch = canvas.part.as_ref().unwrap().active_sketch.as_ref();
                sketch.is_some_and(|sketch| sketch.curves.len() == 4)
            });
        }

        fn run(&mut self, command: &'static str) {
            self.act(RunTool {
                command: command.into(),
            });
        }

        fn change(&mut self, command: &'static str, parameters: Value) {
            let before = self
                .canvas
                .read_with(self.cx, |canvas, _| canvas.scene_version);
            self.canvas
                .update(self.cx, |canvas, cx| canvas.change(command, parameters, cx));
            self.wait_until(command, |canvas, _| canvas.scene_version > before);
        }

        fn choose(&mut self, name: &'static str, choice: &'static str) {
            self.canvas.update(self.cx, |canvas, cx| {
                let form = canvas.form().unwrap().clone();
                form.update(cx, |form, cx| {
                    assert!(form.offers(name, choice), "{choice} is not offered");
                    form.choose(name, choice);
                    cx.notify();
                });
            });
            self.cx.run_until_parked();
        }

        fn click_button(&mut self, selector: &'static str) {
            let button = self.cx.debug_bounds(selector).unwrap().center();
            self.cx.simulate_click(button, Modifiers::default());
            self.cx.run_until_parked();
        }

        /// Looks at the part from above, so that places are easy to click.
        fn look_down(&mut self) {
            self.canvas.update(self.cx, |canvas, cx| {
                canvas.camera = Some(Camera::facing(Plane::GROUND, 5.));
                cx.notify();
            });
            self.cx.run_until_parked();
        }

        fn look_from(&mut self, direction: Vector) {
            self.canvas.update(self.cx, |canvas, cx| {
                let camera = canvas.camera.as_mut().unwrap();
                camera.look_from(direction);
                camera.scale = 5.;
                camera.target = [0., 0., 10.];
                cx.notify();
            });
            self.cx.run_until_parked();
        }

        /// Drags the first arrow as far as makes the size grow by so much.
        fn drag_arrow(&mut self, by: f32) {
            let (from, to) = self.canvas.read_with(self.cx, |canvas, cx| {
                let camera = canvas.camera.unwrap();
                let handle = canvas.handles(cx)[0];
                let shown =
                    |point| canvas.bounds.origin + camera.shown_at(point, canvas.bounds.size);
                let tip = handle.tip(&camera);
                (shown(tip), shown(add(tip, scaled(handle.direction, by))))
            });
            let (left, none) = (MouseButton::Left, Modifiers::default());
            self.cx.simulate_mouse_down(from, left, none);
            self.cx.simulate_mouse_move(to, left, none);
            self.cx.run_until_parked();
            self.cx.simulate_mouse_up(to, left, none);
            self.cx.run_until_parked();
        }

        fn click(&mut self, position: [f32; 2]) {
            let at = self.on_screen(position);
            self.cx.simulate_click(at, Modifiers::default());
            self.cx.run_until_parked();
        }

        /// Clicks what shows at a place in space, from wherever one looks.
        fn choose_file(&mut self, file: PathBuf) {
            self.cx.simulate_path_prompt_response(|_| Some(vec![file]));
            self.cx.run_until_parked();
        }

        fn click_place(&mut self, place: Vector) {
            let at = self.canvas.read_with(self.cx, |canvas, _| {
                let camera = canvas.camera.unwrap();
                canvas.bounds.origin + camera.shown_at(place, canvas.bounds.size)
            });
            self.cx.simulate_click(at, Modifiers::default());
            self.cx.run_until_parked();
        }

        /// Adds what is at the place to the selection.
        fn extend_to(&mut self, place: Vector) {
            let at = self.canvas.read_with(self.cx, |canvas, _| {
                let camera = canvas.camera.unwrap();
                canvas.bounds.origin + camera.shown_at(place, canvas.bounds.size)
            });
            self.cx.simulate_click(at, Modifiers::shift());
            self.cx.run_until_parked();
        }

        fn body_count(&mut self) -> usize {
            self.canvas.read_with(self.cx, |canvas, _| {
                canvas.part.as_ref().unwrap().bodies.len()
            })
        }

        /// Runs a tool, picks what it asks for, and accepts the result.
        fn use_tool(&mut self, command: &'static str, picks: &[Vector]) {
            self.run(command);
            self.wait_for_form();
            for place in picks {
                self.click_place(*place);
            }
            self.wait_for_preview();
            self.confirm();
        }

        /// The same for a tool that asks for several things of any number.
        fn use_tool_with(&mut self, command: &'static str, picks: &[(&str, &[Vector])]) {
            self.run(command);
            self.wait_for_form();
            for (name, places) in picks {
                self.canvas.update(self.cx, |canvas, cx| {
                    let form = canvas.form().unwrap().clone();
                    form.update(cx, |form, _| form.pick_for(name));
                });
                for place in *places {
                    self.click_place(*place);
                }
            }
            self.wait_for_preview();
            self.confirm();
        }

        fn right_click(&mut self, position: [f32; 2]) {
            let at = self.on_screen(position);
            let (right, none) = (MouseButton::Right, Modifiers::default());
            self.cx.simulate_mouse_down(at, right, none);
            self.cx.simulate_mouse_up(at, right, none);
            self.cx.run_until_parked();
        }

        fn shows(&mut self, selector: &'static str) -> bool {
            self.cx.debug_bounds(selector).is_some()
        }

        fn shows_entry(&mut self, label: &str) -> bool {
            let selector: &'static str = Box::leak(format!("MENU_ITEM-{label}").into_boxed_str());
            self.shows(selector)
        }

        /// Where something is once it no longer moves. The engine's answers come
        /// one by one, and each can push down what the side panel shows below.
        fn settled(&mut self, selector: &'static str) -> Bounds<Pixels> {
            let (mut last, mut times) = (None, 0);
            for _ in 0..500 {
                self.cx.run_until_parked();
                let bounds = self.cx.debug_bounds(selector);
                times = if bounds == last { times + 1 } else { 0 };
                last = bounds;
                if let Some(bounds) = bounds.filter(|_| times == 5) {
                    return bounds;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("{selector} does not show");
        }

        /// Clicks at a share of the time that the shown motion takes.
        fn click_on_time(&mut self, share: f32) {
            let time = self.settled("motion-time");
            let place = point(time.left() + time.size.width * share, time.center().y);
            self.cx.simulate_click(place, Modifiers::default());
        }

        fn click_on(&mut self, selector: &'static str) {
            let place = self.settled(selector);
            if selector.starts_with("choice-") {
                // Otherwise the preview of the last choice would do.
                self.canvas
                    .update(self.cx, |canvas, _| canvas.tools.preview = None);
            }
            self.cx.simulate_click(place.center(), Modifiers::default());
            self.cx.run_until_parked();
        }

        fn wait_for_picture(&mut self) {
            for _ in 0..500 {
                self.cx.executor().advance_clock(crate::renders::POLL_DELAY);
                self.cx.run_until_parked();
                let is_there = |canvas: &PartCanvas, _: &App| canvas.picture().is_some();
                if self.canvas.read_with(self.cx, is_there) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            self.wait_until("there is an image", |canvas, _| canvas.picture().is_some());
        }

        fn wait_for_form(&mut self) {
            self.wait_until("the form is open", |canvas, _| canvas.form().is_some());
            self.cx.run_until_parked();
        }

        fn wait_for_preview(&mut self) {
            self.wait_for_form();
            // The scene of an earlier change can still come and start it anew.
            for _ in 0..100 {
                self.cx.executor().advance_clock(Duration::from_millis(200));
                self.cx.run_until_parked();
                let is_shown = self.canvas.read_with(self.cx, |canvas, cx| {
                    let form = canvas.form().unwrap().read(cx);
                    assert_eq!(form.refusal, None);
                    canvas.tools.preview.is_some() && !canvas.tools.awaits_preview()
                });
                if is_shown {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            self.canvas.read_with(self.cx, |canvas, cx| {
                let arguments = canvas.form().unwrap().read(cx).arguments(cx);
                panic!("the preview of {arguments:?} did not show");
            });
        }

        fn confirm(&mut self) {
            self.cx.dispatch_action(menu::Confirm);
            self.wait_until("the change is made", |canvas, _| {
                canvas.form().is_none() && canvas.tools.preview.is_none()
            });
        }

        fn face_count(&mut self) -> usize {
            self.canvas.read_with(self.cx, |canvas, _| {
                canvas.part.as_ref().unwrap().faces.len()
            })
        }
    }

    async fn open_part(cx: &mut TestAppContext) -> Option<TestPart<'_>> {
        if std::env::var_os("ZEE_SOLIDCRAFT").is_none() {
            eprintln!("skipped: ZEE_SOLIDCRAFT is not set");
            return None;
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
        let file = root.join("bracket.sc");
        let engine = SolidCraft::locate(file.clone());
        engine.create_design(&cx.executor()).await.unwrap();

        let file_system = fs::RealFs::new(None, cx.executor());
        let project = Project::test_with_worktree_trust(file_system, [root.as_path()], cx).await;
        let path = project.read_with(cx, |project, cx| {
            project.project_path_for_absolute_path(&file, cx).unwrap()
        });
        cx.update(|cx| {
            let store = project.read(cx).worktree_store();
            let trust = TrustedWorktrees::try_get_global(cx).unwrap();
            trust.update(cx, |trust, cx| {
                let worktree = PathTrust::Worktree(path.worktree_id);
                trust.trust(&store, HashSet::from_iter([worktree]), cx);
            });
        });
        let (windows, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = windows.read_with(cx, |windows, _| windows.workspace().clone());
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let view = cx.new(|cx| WorkbenchView::new(project.clone(), file.clone(), path, cx));
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        let canvas = view.read_with(cx, |view, _| view.canvas().clone());
        let mut part = TestPart {
            _folder: folder,
            file,
            project,
            view,
            canvas,
            cx,
        };
        part.wait_until("the part is shown", |canvas, _| canvas.camera.is_some());
        Some(part)
    }

    #[test]
    fn test_positions_are_rounded() {
        assert_eq!(snapped([1.2, -3.7], 0.5), [1., -3.5]);
        assert_eq!(snapped([0.31, 0.], 0.1), [0.3, 0.]);
    }

    /// Clicks a place of the open sheet, in millimetres from its top left.
    fn click_sheet(part: &mut TestPart, at: [f32; 2]) {
        part.cx.run_until_parked();
        let place = part
            .canvas
            .read_with(part.cx, |canvas, _| canvas.sheet_on_screen(at).unwrap());
        part.cx.simulate_click(place, Modifiers::default());
        part.cx.run_until_parked();
    }

    fn wait_for_objects(part: &mut TestPart, kind: &'static str, count: usize) {
        let what = format!("the sheet has {count} of {kind}");
        part.wait_until(&what, |canvas, _| canvas.sheet_objects(kind).len() == count);
    }

    #[gpui::test]
    async fn test_draws_the_part_on_a_sheet(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        for (command, parameters) in [
            ("sketch.create", json!({ "plane": "XY" })),
            (
                "sketch.rectangle.two_point",
                json!({ "p0": [-30, -20], "p1": [30, 20] }),
            ),
            (
                "sketch.circle.center",
                json!({ "center": [10, 0], "radius": 6 }),
            ),
            ("sketch.finish", json!({})),
            (
                "solid.extrude",
                json!({ "distance": 12, "profiles": [{ "point": [-20, 0] }] }),
            ),
        ] {
            part.change(command, parameters);
        }
        part.wait_until("there is a body", |canvas, _| canvas.has_bodies());

        part.canvas
            .update(part.cx, |canvas, cx| canvas.create_drawing(cx));
        wait_for_objects(&mut part, "view", 4);
        // The widest upright view shows the hole from above.
        let top = part.canvas.read_with(part.cx, |canvas, _| {
            let views = canvas.sheet_objects("view").into_iter();
            let is_top = |[width, height]: [f32; 2]| (width / height - 1.5).abs() < 0.01;
            views
                .map(|(_, extent)| extent)
                .find(|extent| is_top(extent.size()))
                .unwrap()
        });
        let [x, y] = top.middle();
        let scale = top.size()[0] / 60.;
        let tool = |tool| crate::UseSheetTool { tool };

        // One edge and a place, then two edges and a place.
        part.act(tool(crate::SheetTool::Dimension));
        click_sheet(&mut part, [x, top.max[1]]);
        part.wait_until("the edge is found", |canvas, _| canvas.picked_lines() == 1);
        click_sheet(&mut part, [x, top.max[1] + 15.]);
        wait_for_objects(&mut part, "dimension", 1);
        click_sheet(&mut part, [x + 16. * scale, y]);
        part.wait_until("the hole is found", |canvas, _| canvas.picked_lines() == 1);
        click_sheet(&mut part, [top.min[0], y + 5.]);
        part.wait_until("the side is found", |canvas, _| canvas.picked_lines() == 2);
        click_sheet(&mut part, [x, top.min[1] - 12.]);
        wait_for_objects(&mut part, "dimension", 2);

        part.act(tool(crate::SheetTool::CenterMark));
        click_sheet(&mut part, [x + 16. * scale, y]);
        wait_for_objects(&mut part, "centre_mark", 1);
        part.act(menu::Cancel);

        // The distance of the hole reads 40, and takes a tolerance.
        let sizes: Vec<_> = part.canvas.read_with(part.cx, |canvas, _| {
            let dimensions = canvas.sheet_objects("dimension").into_iter();
            dimensions.map(|(_, extent)| extent).collect()
        });
        let above = sizes
            .iter()
            .find(|extent| extent.min[1] < top.min[1])
            .unwrap();
        click_sheet(&mut part, [above.middle()[0], above.min[1] + 1.]);
        part.wait_until("the dimension is read", |canvas, _| {
            let details = canvas.sheet_details();
            details.is_some_and(|details| details["measured_text"] == "40.00")
        });
        part.click_on("sheet-field-Tolerance");
        part.cx.simulate_input("H7");
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("the tolerance shows", |canvas, _| {
            let details = canvas.sheet_details();
            details.is_some_and(|details| details["text"] == "40.00 H7")
        });
        part.act(DeleteSelection);
        wait_for_objects(&mut part, "dimension", 1);
        part.act(Undo);
        wait_for_objects(&mut part, "dimension", 2);

        part.act(tool(crate::SheetTool::Note));
        click_sheet(&mut part, [40., 270.]);
        part.cx.simulate_input("Remove burrs");
        part.cx.dispatch_action(menu::Confirm);
        wait_for_objects(&mut part, "note", 1);
        let note = part
            .canvas
            .read_with(part.cx, |canvas, _| canvas.sheet_objects("note")[0].1);
        assert!((note.min[0] - 40.).abs() < 2., "{note:?}");
        part.act(menu::Cancel);

        // A drag moves what is under the mouse.
        let (left, none) = (MouseButton::Left, Modifiers::default());
        let [from, to] = part.canvas.read_with(part.cx, |canvas, _| {
            let [x, y] = note.middle();
            [[x, y], [x + 30., y - 10.]].map(|at| canvas.sheet_on_screen(at).unwrap())
        });
        part.cx.simulate_mouse_down(from, left, none);
        part.cx.simulate_mouse_move(to, left, none);
        part.cx.simulate_mouse_up(to, left, none);
        part.wait_until("the note has moved", |canvas, _| {
            let moved = canvas.sheet_objects("note")[0].1;
            (moved.min[0] - note.min[0] - 30.).abs() < 0.2
                && (moved.min[1] - note.min[1] + 10.).abs() < 0.2
        });

        part.act(menu::Cancel);
        part.click_on("sheet-field-Title");
        part.cx.simulate_input("Bracket");
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("the title is set", |canvas, _| {
            canvas.sheet_cell("title") == Some("Bracket".into())
        });

        part.act(tool(crate::SheetTool::SectionView));
        click_sheet(&mut part, [top.min[0] - 6., y]);
        click_sheet(&mut part, [top.max[0] + 6., y + 0.5]);
        click_sheet(&mut part, [x, top.min[1] - 5.]);
        wait_for_objects(&mut part, "view", 5);
        part.act(tool(crate::SheetTool::DetailView));
        click_sheet(&mut part, [x + 10. * scale, y]);
        click_sheet(&mut part, [x + 10. * scale + 8., y]);
        wait_for_objects(&mut part, "view", 6);
        part.act(tool(crate::SheetTool::ProjectedView));
        click_sheet(&mut part, [x - 20. * scale, y]);
        click_sheet(&mut part, [top.min[0] - 20., y]);
        wait_for_objects(&mut part, "view", 7);

        // The files go where the person says, and not where the engine may write.
        let exports = tempfile::tempdir().unwrap();
        for format in ["pdf", "dxf", "svg", "png"] {
            let file = exports.path().join("sheet").with_extension(format);
            part.canvas.update(part.cx, |canvas, cx| {
                canvas.export_sheet(format, cx);
            });
            part.cx.run_until_parked();
            part.cx.simulate_new_path_selection(|_| Some(file.clone()));
            for _ in 0..200 {
                part.cx.run_until_parked();
                if file.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(std::fs::metadata(&file).unwrap().len() > 1000, "{format}");
        }

        // Tools for parts say why they do nothing.
        part.act(Extrude);
        part.canvas.read_with(part.cx, |canvas, cx| {
            assert!(canvas.form().is_none());
            let notice = canvas.design.read(cx).notice_text();
            assert!(notice.unwrap().contains("Switch back to the part"));
        });

        // The drawing is part of the file, and follows the part.
        let project = part.project.clone();
        let saved = part.view.update_in(part.cx, |view, window, cx| {
            view.save(SaveOptions::default(), project, window, cx)
        });
        part.wait_until("the part is saved", |canvas, cx| {
            !canvas.design.read(cx).is_dirty(cx)
        });
        saved.await.unwrap();
        part.canvas
            .update(part.cx, |canvas, cx| canvas.close_drawing(cx));
        part.cx.run_until_parked();
        assert!(part.canvas.read_with(part.cx, |canvas, _| {
            !canvas.is_on_sheet() && canvas.has_bodies()
        }));
        part.change(
            "parameters.change",
            json!({ "name": "d1", "expression": "24" }),
        );
        part.canvas
            .update(part.cx, |canvas, cx| canvas.open_first_drawing(cx));
        wait_for_objects(&mut part, "view", 7);
        part.wait_until("a view is twice as deep", |canvas, _| {
            let views = canvas.sheet_objects("view").into_iter();
            let mut ratios = views.map(|(_, extent)| extent.size()[0] / extent.size()[1]);
            ratios.any(|ratio| (ratio - 60. / 24.).abs() < 0.01)
        });
    }

    #[gpui::test]
    async fn test_a_long_view_is_broken_and_printed(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let size = json!({ "length": 300, "width": 20, "height": 20 });
        part.change("solid.box", size);
        part.wait_until("there is a body", |canvas, _| canvas.has_bodies());
        part.canvas
            .update(part.cx, |canvas, cx| canvas.create_drawing(cx));
        wait_for_objects(&mut part, "view", 4);
        let long = |canvas: &PartCanvas| {
            let views = canvas.sheet_objects("view").into_iter();
            let views = views.map(|(_, extent)| extent);
            views
                .filter(|extent| (extent.size()[0] / extent.size()[1] - 15.).abs() < 0.1)
                .max_by(|one, other| one.min[1].total_cmp(&other.min[1]))
        };
        let view = part.canvas.read_with(part.cx, |canvas, _| long(canvas));
        let view = view.unwrap();
        let (left, length) = (view.min[0], view.size()[0]);
        let y = view.middle()[1];
        let width_there = move |canvas: &PartCanvas| {
            let views = canvas.sheet_objects("view").into_iter();
            let mut views = views.map(|(_, extent)| extent);
            views
                .find(|extent| (extent.middle()[1] - y).abs() < 1. && extent.min[0] < left + 1.)
                .map(|extent| extent.size()[0])
        };

        let tool = crate::SheetTool::BreakView;
        part.act(crate::UseSheetTool { tool });
        click_sheet(&mut part, [left + length * 0.2, y]);
        click_sheet(&mut part, [left + length * 0.5, y]);
        let once = length * 0.7 + 5.;
        part.wait_until("the view is shorter", |canvas, _| {
            width_there(canvas).is_some_and(|width| (width - once).abs() < 0.1)
        });
        // Beyond the first break, a place on the paper is further along the part.
        click_sheet(&mut part, [left + length * 0.4 + 5., y]);
        click_sheet(&mut part, [left + length * 0.6 + 5., y]);
        let twice = length * 0.5 + 10.;
        part.wait_until("the view is shorter still", |canvas, _| {
            width_there(canvas).is_some_and(|width| (width - twice).abs() < 0.1)
        });
        part.act(menu::Cancel);

        part.canvas
            .update(part.cx, |canvas, cx| canvas.print_drawing(cx));
        for _ in 0..500 {
            part.cx.run_until_parked();
            if part.cx.opened_path().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let printed = part.cx.opened_path().unwrap();
        assert!(std::fs::read(&printed).unwrap().starts_with(b"%PDF"));
    }

    #[gpui::test]
    async fn test_renders_images_of_the_part(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let size = json!({ "length": 60, "width": 30, "height": 20 });
        part.change("solid.box", size);
        part.wait_until("there is a body", |canvas, _| canvas.has_bodies());
        part.click_on("View");
        part.click_on("MENU_ITEM-Render an Image");
        part.click_on("render-start");
        part.wait_for_picture();
        let pixels = |part: &mut TestPart| {
            let (title, image) = part
                .canvas
                .read_with(part.cx, |canvas, _| canvas.picture())
                .unwrap();
            let pixels = image::load_from_memory(&image.bytes).unwrap().into_rgba8();
            (title, pixels)
        };
        let (title, image) = pixels(&mut part);
        assert_eq!(title, "This View");
        // The part is in the same place as on the canvas.
        part.canvas.read_with(part.cx, |canvas, _| {
            let (camera, canvas) = (canvas.camera.unwrap(), canvas.bounds.size);
            let factor = image.width() as f32 / canvas.width.as_f32();
            let extent = Extent {
                min: [0.; 3],
                max: [60., 30., 20.],
            };
            let shown = extent.corners().map(|corner| {
                let shown = camera.shown_at(corner, canvas);
                [shown.x.as_f32() * factor, shown.y.as_f32() * factor]
            });
            let background = *image.get_pixel(0, 0);
            let covered = image.enumerate_pixels();
            let covered: Vec<_> = covered
                .filter(|(_, _, pixel)| **pixel != background)
                .map(|(x, y, _)| [x as f32, y as f32])
                .collect();
            for side in [0, 1] {
                let low = |places: &[[f32; 2]]| {
                    places
                        .iter()
                        .map(|place| place[side])
                        .fold(f32::MAX, f32::min)
                };
                let high =
                    |places: &[[f32; 2]]| places.iter().map(|place| place[side]).fold(0., f32::max);
                assert!((low(&shown) - low(&covered)).abs() < 3.);
                assert!((high(&shown) - high(&covered)).abs() < 3.);
            }
        });
        let folder = part.file.parent().unwrap().to_owned();
        let file = folder.join("picture.png");
        part.click_on("picture-save");
        let chosen = file.clone();
        part.cx.simulate_new_path_selection(|_| Some(chosen));
        part.wait_until("the image is saved", |_, _| file.exists());
        part.act(menu::Cancel);
        part.canvas
            .read_with(part.cx, |canvas, _| assert!(canvas.picture().is_none()));

        // A saved shot stays in the design, and the light changes the image.
        part.click_on("render-save-shot");
        part.wait_until("the shot is saved", |canvas, _| {
            canvas.shot_names() == ["Shot 1"]
        });
        let mut images = Vec::new();
        for light in 0..3 {
            part.canvas
                .update(part.cx, |canvas, _| canvas.keep_only_light(light));
            part.click_on("render-shot-0");
            part.wait_for_picture();
            let (title, image) = pixels(&mut part);
            assert_eq!(title, "Shot 1");
            images.push(image);
            part.act(menu::Cancel);
        }
        assert!(images[0] != images[1] && images[1] != images[2] && images[0] != images[2]);

        let shots = folder.join("shots");
        std::fs::create_dir(&shots).unwrap();
        part.click_on("render-all");
        part.choose_file(shots.clone());
        let saved = shots.join("Shot 1.png");
        for _ in 0..500 {
            part.cx.executor().advance_clock(crate::renders::POLL_DELAY);
            part.cx.run_until_parked();
            if saved.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(saved.exists());
        part.click_on("render-shot-remove-0");
        part.wait_until("the shot is gone", |canvas, _| {
            canvas.shot_names().is_empty()
        });
    }

    #[gpui::test]
    async fn test_sheets_list_and_number_parts(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        for (command, parameters) in [
            ("sketch.create", json!({ "plane": "XY" })),
            (
                "sketch.rectangle.two_point",
                json!({ "p0": [-30, -20], "p1": [30, 20] }),
            ),
            ("sketch.finish", json!({})),
            (
                "solid.extrude",
                json!({
                    "distance": 12,
                    "operation": "new_component",
                    "profiles": [{ "point": [0, 0] }],
                }),
            ),
        ] {
            part.change(command, parameters);
        }
        part.wait_until("there is a body", |canvas, _| canvas.has_bodies());
        part.canvas
            .update(part.cx, |canvas, cx| canvas.create_drawing(cx));
        wait_for_objects(&mut part, "view", 4);
        let top = part.canvas.read_with(part.cx, |canvas, _| {
            let views = canvas.sheet_objects("view").into_iter();
            let is_top = |[width, height]: [f32; 2]| (width / height - 1.5).abs() < 0.01;
            views
                .map(|(_, extent)| extent)
                .find(|extent| is_top(extent.size()))
                .unwrap()
        });
        let [x, y] = top.middle();
        let tool = |tool| crate::UseSheetTool { tool };

        part.act(tool(crate::SheetTool::CenterLine));
        click_sheet(&mut part, [top.min[0], y + 5.]);
        part.wait_until("one side is found", |canvas, _| canvas.picked_lines() == 1);
        click_sheet(&mut part, [top.max[0], y + 5.]);
        wait_for_objects(&mut part, "centre_line", 1);
        part.act(menu::Cancel);

        part.click_on("drawing-tables");
        part.click_on("MENU_ITEM-Parts List");
        wait_for_objects(&mut part, "parts_list", 1);
        part.act(tool(crate::SheetTool::Balloon));
        click_sheet(&mut part, [x + 5., top.max[1]]);
        part.wait_until("the edge is found", |canvas, _| canvas.picked_lines() == 1);
        let place = [x + 20., top.max[1] + 15.];
        click_sheet(&mut part, place);
        wait_for_objects(&mut part, "balloon", 1);
        let balloon = part
            .canvas
            .read_with(part.cx, |canvas, _| canvas.sheet_objects("balloon")[0].1);
        assert!(balloon.min[0] <= place[0] && place[0] <= balloon.max[0]);
        assert!(balloon.min[1] <= place[1] && place[1] <= balloon.max[1]);
        part.act(menu::Cancel);

        let right = MouseButton::Right;
        let at = part.canvas.read_with(part.cx, |canvas, _| {
            canvas.sheet_on_screen([x - 10., y - 5.]).unwrap()
        });
        part.cx.simulate_mouse_down(at, right, Modifiers::default());
        part.cx.simulate_mouse_up(at, right, Modifiers::default());
        part.click_on("MENU_ITEM-Show Hidden Lines");
        part.wait_until("hidden lines show", |canvas, _| {
            canvas.sheet_details().is_some_and(|details| {
                details["settings"]["visual_style"]["value"] == "visible_hidden"
            })
        });

        let size = |canvas: &PartCanvas| canvas.sheet_size().map(|size| size.map(f32::round));
        part.click_on("drawing-sheets");
        part.click_on("MENU_ITEM-Paper A2");
        part.wait_until("the paper is larger", |canvas, _| {
            size(canvas) == Some([594., 420.])
        });
        part.click_on("drawing-sheets");
        part.click_on("MENU_ITEM-Portrait");
        part.wait_until("the paper is upright", |canvas, _| {
            size(canvas) == Some([420., 594.])
        });
        part.click_on("drawing-sheets");
        part.click_on("MENU_ITEM-Add Sheet");
        wait_for_objects(&mut part, "view", 0);
        part.click_on("drawing-sheets");
        part.click_on("MENU_ITEM-Delete This Sheet");
        wait_for_objects(&mut part, "view", 4);
    }

    #[gpui::test]
    async fn test_planes_can_be_hidden(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.change(
            "construct.plane.offset",
            json!({ "base": "XY", "offset": 40 }),
        );
        let planes = |canvas: &PartCanvas| canvas.part.as_ref().unwrap().planes.len();
        part.wait_until("the plane shows", |canvas, _| planes(canvas) == 1);
        part.look_down();
        part.right_click([3., 3.]);
        assert!(part.shows_entry("Hide Plane1"));
        part.click_on("MENU_ITEM-Hide Plane1");
        part.wait_until("the plane is hidden", |canvas, _| planes(canvas) == 0);
        part.right_click([3., 3.]);
        part.click_on("MENU_ITEM-Show All Planes");
        part.wait_until("the plane is back", |canvas, _| planes(canvas) == 1);
    }

    #[gpui::test]
    async fn test_arrows_set_sizes(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        // The arrow of a plane points to where the engine puts the plane.
        for base in ["XY", "XZ", "YZ"] {
            part.act(RunTool {
                command: "construct.plane.offset".into(),
            });
            part.wait_for_form();
            part.canvas.update(part.cx, |canvas, cx| {
                let form = canvas.form().unwrap();
                form.update(cx, |form, cx| {
                    form.choose("base", base);
                    cx.notify();
                });
            });
            part.wait_for_preview();
            let tail = part.canvas.read_with(part.cx, |canvas, cx| {
                canvas.handles(cx)[0].tail().map(f32::round)
            });
            let count = part.canvas.read_with(part.cx, |canvas, _| {
                canvas.part.as_ref().unwrap().planes.len()
            });
            part.act(menu::Confirm);
            part.wait_until("the plane is there", |canvas, _| {
                canvas.part.as_ref().unwrap().planes.len() > count
            });
            let origin = part.canvas.read_with(part.cx, |canvas, _| {
                let planes = &canvas.part.as_ref().unwrap().planes;
                planes.last().unwrap().plane.origin.map(f32::round)
            });
            assert_eq!(tail, origin, "from {base}");
        }

        // The same for a sketch that stands upright.
        for (command, parameters) in [
            ("sketch.create", json!({ "plane": "XZ" })),
            (
                "sketch.circle.center",
                json!({ "center": [0, 0], "radius": 5 }),
            ),
            ("sketch.finish", json!({})),
        ] {
            part.change(command, parameters);
        }
        part.act(Extrude);
        part.wait_for_preview();
        part.canvas.read_with(part.cx, |canvas, cx| {
            let extent = canvas.tools.preview.as_ref().unwrap().solid_extent();
            let extent = extent.unwrap();
            let tail = canvas.handles(cx)[0].tail()[1];
            let end = extent.min[1] + extent.max[1];
            assert!((tail - end).abs() < 0.1, "{tail} is not {end}");
        });
        part.act(menu::Cancel);

        part.act(Sketch);
        part.wait_until("a sketch is open", |canvas, _| {
            canvas.active_plane().is_some()
        });
        part.drag_rectangle([[-20., -10.], [20., 10.]]);
        part.act(Extrude);
        // The view turns back when the sketch closes, and the preview starts anew.
        part.wait_until("the sketch is closed", |canvas, _| {
            canvas.active_plane().is_none()
        });
        part.wait_for_preview();
        let top = |canvas: &PartCanvas| {
            let shown = canvas.tools.preview.as_ref().or(canvas.part.as_ref());
            shown.unwrap().solid_extent().map(|extent| extent.max[2])
        };
        part.look_from([1., -1., 1.]);
        part.drag_arrow(15.);
        // Without waiting, as the test clock stands still.
        part.wait_until("the preview is higher", |canvas, _| {
            top(canvas).is_some_and(|top| top > 20.)
        });
        assert!(
            part.canvas
                .read_with(part.cx, |canvas, _| canvas.dragged.is_none())
        );
        let height = part.canvas.read_with(part.cx, |canvas, cx| {
            canvas.form().unwrap().read(cx).sized(cx).unwrap().1
        });
        assert!((height - 25.).abs() <= 1., "{height}");
        part.act(menu::Confirm);
        part.wait_until("the solid is there", |canvas, _| {
            canvas.has_bodies() && top(canvas) == Some(height)
        });

        // Rounding an edge goes into the part, and never below nothing.
        part.look_down();
        part.click([0., -10.]);
        part.run("solid.fillet");
        part.wait_for_preview();
        part.look_from([1., -1., 1.]);
        let direction = part.canvas.read_with(part.cx, |canvas, cx| {
            let direction = canvas.handles(cx)[0].direction;
            direction.map(|side| (side * 10.).round() / 10.)
        });
        assert_eq!(direction, [0., 0.7, -0.7]);
        part.drag_arrow(2.);
        let radius = |part: &mut TestPart| {
            part.canvas.read_with(part.cx, |canvas, cx| {
                canvas.form().unwrap().read(cx).sized(cx).unwrap().1
            })
        };
        assert!((radius(&mut part) - 4.).abs() <= 1.);
        part.drag_arrow(-50.);
        let least = radius(&mut part);
        assert!(least > 0. && least <= 2., "{least}");
        part.act(menu::Cancel);
    }

    #[gpui::test]
    async fn test_a_section_shows_the_inside(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        for (command, parameters) in [
            ("sketch.create", json!({ "plane": "XY" })),
            (
                "sketch.circle.center",
                json!({ "center": [0, 0], "radius": 10 }),
            ),
            (
                "sketch.circle.center",
                json!({ "center": [0, 0], "radius": 6 }),
            ),
            ("sketch.finish", json!({})),
            (
                "solid.extrude",
                json!({ "distance": 20, "operation": "new", "profiles": [{ "point": [8, 0] }] }),
            ),
        ] {
            part.change(command, parameters);
        }
        part.wait_until("there is a tube", |canvas, _| canvas.has_bodies());
        part.look_from([1., -1., 1.]);
        part.act(ToggleSection);
        part.cx.run_until_parked();
        assert!(part.shows("section-panel"));
        part.canvas.read_with(part.cx, |canvas, _| {
            let whole = canvas.part.as_ref().unwrap();
            let cut = canvas.seen_part().unwrap();
            assert_eq!(cut.faces.len(), whole.faces.len());
            // Both walls are closed, and the hole is not.
            assert_eq!(cut.caps.len(), 1);
            let area = cut.cap_area();
            assert!((area - 2. * 4. * 20.).abs() < 1., "{area}");
        });
        let pick = |part: &mut TestPart, at: Vector| {
            part.canvas.update(part.cx, |canvas, cx| {
                let place = canvas.camera.unwrap().shown_at(at, canvas.bounds.size);
                canvas.click_at(canvas.bounds.origin + place, false, cx);
                canvas.selected_face()
            })
        };
        assert_eq!(pick(&mut part, [8., 0., 10.]), None, "the wall is cut");
        let (inside, _) = pick(&mut part, [-2., 5.6, 6.]).expect("the inside shows");
        assert!(inside[1] > 5.);

        let distance = |part: &mut TestPart| {
            part.canvas.read_with(part.cx, |canvas, _| {
                canvas.section.as_ref().unwrap().distance
            })
        };
        assert_eq!(distance(&mut part), 0.);
        part.drag_arrow(5.);
        let moved = distance(&mut part);
        assert!((moved - 5.).abs() <= 1., "{moved}");
        part.canvas.read_with(part.cx, |canvas, _| {
            let area = canvas.seen_part().unwrap().cap_area();
            assert!(area < 2. * 9. * 20. && area > 160., "{area}");
        });
        part.act(ToggleSection);
        part.cx.run_until_parked();
        assert!(!part.shows("section-panel"));
        part.canvas.read_with(part.cx, |canvas, _| {
            assert!(canvas.seen_part().unwrap().caps.is_empty());
        });
    }

    #[gpui::test]
    async fn test_moves_a_joint_in_one_undo_step(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let mut commands = Vec::new();
        for name in ["Frame", "Arm"] {
            for (command, parameters) in [
                ("component.create", json!({ "name": name, "parent": 0 })),
                (
                    "sketch.create",
                    json!({ "plane": "XY", "name": format!("{name} Disc") }),
                ),
                (
                    "sketch.circle.center",
                    json!({ "center": [0, 0], "radius": 5 }),
                ),
                ("sketch.finish", json!({})),
                (
                    "solid.extrude",
                    json!({ "distance": 4, "operation": "new_body" }),
                ),
            ] {
                commands.push(json!({ "command": command, "params": parameters }));
            }
        }
        let at =
            json!({ "point": [0, 0, 0], "z": [0, 0, 1], "x": [1, 0, 0], "occurrence": "Arm:1" });
        let joint = json!({ "type": "revolute", "a": "Frame:1", "b": "Arm:1", "at": at });
        commands.push(json!({ "command": "component.activate", "params": { "component": 0 } }));
        commands.push(json!({ "command": "joint.as_built", "params": joint }));
        part.canvas.update(part.cx, |canvas, cx| {
            canvas.change("batch", json!({ "commands": commands }), cx)
        });
        part.wait_until("there is a joint", |canvas, _| {
            canvas.joint_values() == [0.]
        });
        part.cx.run_until_parked();
        let undo_depth = |part: &mut TestPart| {
            part.canvas.read_with(part.cx, |canvas, cx| {
                let session = canvas.session(cx).unwrap();
                session.read(cx).state().undo_depth
            })
        };
        let before = undo_depth(&mut part);

        let track = part.cx.debug_bounds("joint-0").unwrap();
        let at = |share: f32| point(track.left() + track.size.width * share, track.center().y);
        let (left, none) = (MouseButton::Left, gpui::Modifiers::default());
        part.cx.simulate_mouse_down(at(0.6), left, none);
        part.wait_until("the joint has turned", |canvas, _| {
            canvas.joint_values().iter().any(|angle| *angle > 10.)
        });
        let first = part
            .canvas
            .read_with(part.cx, |canvas, _| canvas.joint_values()[0]);
        // The first move only starts the drag.
        part.cx.simulate_mouse_move(at(0.7), left, none);
        part.cx.simulate_mouse_move(at(0.8), left, none);
        part.wait_until("the joint has turned further", |canvas, _| {
            canvas
                .joint_values()
                .iter()
                .any(|angle| *angle > first + 10.)
        });
        part.cx.simulate_mouse_up(at(0.8), left, none);
        assert_eq!(undo_depth(&mut part), before + 1);
        part.act(Undo);
        part.wait_until("the joint is back", |canvas, _| {
            canvas.joint_values() == [0.]
        });
    }

    #[gpui::test]
    async fn test_builds_a_part_from_a_sketch_and_its_history(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let start = part.canvas.read_with(part.cx, |canvas, _| canvas.camera);
        part.act(Sketch);
        part.wait_until("a sketch is open", |canvas, _| {
            canvas.active_plane().is_some()
        });
        part.drag_rectangle([[-20., -10.], [20., 10.]]);

        part.act(Extrude);
        // The part without its open sketch starts the preview anew.
        part.wait_until("the sketch is closed", |canvas, _| {
            canvas.active_plane().is_none()
        });
        part.wait_for_preview();
        part.canvas.read_with(part.cx, |canvas, cx| {
            assert!(canvas.is_typing(cx));
            assert!(canvas.tools.drawing.is_none());
            assert_eq!(canvas.camera, start);
            let preview = canvas.tools.preview.as_ref().unwrap();
            assert_eq!(preview.faces.len(), 6);
            assert_eq!(preview.extent().unwrap().max[2], 10.);
            assert!(canvas.part.as_ref().unwrap().bodies.is_empty());
        });
        part.cx.simulate_input("35");
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("the part is higher", |canvas, _| {
            canvas.part.as_ref().unwrap().extent().unwrap().max[2] == 35.
        });

        // A second solid on top of the first one joins it.
        part.canvas.update(part.cx, |canvas, cx| {
            canvas.camera = Some(Camera::facing(Plane::GROUND, 5.));
            canvas.click_at(canvas.bounds.center(), false, cx);
            assert_eq!(canvas.selected_face(), Some(([0., 0., 35.], true)));
        });
        part.act(Sketch);
        part.wait_until("a sketch is open", |canvas, _| {
            canvas.active_plane().is_some()
        });
        part.drag_rectangle([[-4., -4.], [4., 4.]]);
        part.act(Extrude);
        part.wait_for_preview();
        part.confirm();
        part.wait_until("there is a boss", |canvas, _| {
            canvas.part.as_ref().unwrap().extent().unwrap().max[2] == 45.
        });
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(canvas.part.as_ref().unwrap().bodies.len(), 1);
        });
        part.wait_until("the step is shown", |canvas, _| canvas.inspector.is_some());
        part.canvas.update_in(part.cx, |canvas, window, cx| {
            let inspector = canvas.inspector.as_ref().unwrap().as_ref().unwrap();
            inspector.update(cx, |inspector, cx| inspector.edit(0, window, cx));
        });
        part.cx.run_until_parked();
        // Another step opens while a person is still typing.
        part.cx.simulate_input("12");
        let first = part.canvas.read_with(part.cx, |canvas, cx| {
            let session = canvas.session(cx).unwrap();
            session.read(cx).state().history.clone().unwrap().steps[0].clone()
        });
        part.canvas
            .update(part.cx, |canvas, cx| canvas.select_step(&first, cx));
        part.wait_until("the typed distance is used", |canvas, _| {
            canvas.part.as_ref().unwrap().extent().unwrap().max[2] == 47.
        });

        let history = |canvas: &PartCanvas, cx: &App| {
            let session = canvas.session(cx).unwrap();
            session.read(cx).state().history.clone().unwrap()
        };
        let before = part.canvas.read_with(part.cx, history);
        assert_eq!(before.steps.len(), 4);
        part.act(TogglePlayback);
        part.wait_until("the history is played", |canvas, _| {
            canvas.playback.is_some()
        });
        let mut heights = Vec::new();
        for _ in 0..before.steps.len() {
            let height = part.canvas.read_with(part.cx, |canvas, _| {
                let shown = canvas.playback.as_ref().unwrap();
                shown.extent().map_or(0., |extent| extent.max[2])
            });
            heights.push(height);
            part.cx.executor().advance_clock(Duration::from_millis(500));
            part.cx.run_until_parked();
        }
        assert_eq!(heights, [0., 0., 35., 35.]);
        part.cx.executor().advance_clock(Duration::from_millis(500));
        part.wait_until("the playback ends", |canvas, _| canvas.playback.is_none());
        assert_eq!(part.canvas.read_with(part.cx, history), before);

        // An earlier step changes what was built on it.
        let step = before.steps[1].clone();
        part.canvas
            .update(part.cx, |canvas, cx| canvas.select_step(&step, cx));
        part.wait_until("the step is shown", |canvas, _| canvas.inspector.is_some());
        part.canvas.update_in(part.cx, |canvas, window, cx| {
            let inspector = canvas.inspector.as_ref().unwrap().as_ref().unwrap();
            inspector.update(cx, |inspector, cx| inspector.edit(0, window, cx));
        });
        part.cx.run_until_parked();
        part.cx.simulate_input("20");
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("the whole part is lower", |canvas, _| {
            canvas.part.as_ref().unwrap().extent().unwrap().max[2] == 32.
        });
        part.act(Undo);
        part.wait_until("the change is undone", |canvas, _| {
            canvas.part.as_ref().unwrap().extent().unwrap().max[2] == 47.
        });

        let empty = std::fs::metadata(&part.file).unwrap().len();
        let project = part.project.clone();
        let save = part.view.update_in(part.cx, |view, window, cx| {
            assert!(view.is_dirty(cx));
            view.save(SaveOptions::default(), project, window, cx)
        });
        save.await.unwrap();
        part.view
            .read_with(part.cx, |view, cx| assert!(!view.is_dirty(cx)));
        assert!(std::fs::metadata(&part.file).unwrap().len() > empty);
    }

    #[gpui::test]
    async fn test_the_tools_fit_the_engine(cx: &mut TestAppContext) {
        let Some(part) = open_part(cx).await else {
            return;
        };
        let session = part
            .canvas
            .read_with(part.cx, |canvas, cx| canvas.session(cx).unwrap());
        let commands = session.read_with(part.cx, |session, _| session.commands().clone());
        let mut problems = Vec::new();
        for operation in layout::operations() {
            let name = operation.command;
            // Two of them are tools of the engine and not commands, and the
            // library gives a material all that the engine needs.
            if name == "measure" || matches!(operation.kind, Kind::MaterialLibrary) {
                continue;
            }
            if !commands.iter().any(|command| command.name == name) {
                problems.push(format!("{name} does not exist"));
                continue;
            }
            let details = session.update(part.cx, |session, cx| {
                session.query_as::<CommandDetails>("describe_command", json!({ "id": name }), cx)
            });
            let details = details.await.unwrap();
            // Some inputs are described only in words, for each way to use them.
            let is_mentioned = |name: &str| {
                let words = details
                    .words
                    .split(|letter: char| !letter.is_alphanumeric() && letter != '_');
                words.into_iter().any(|word| word == name)
            };
            let parameters = details.parameters();
            let mut given = Vec::new();
            match operation.kind {
                Kind::Form(fields) | Kind::Check(fields) => {
                    for field in fields {
                        match field.input {
                            Input::Pick(layout::Target::PlaceOf(_)) => given.push(field.name),
                            Input::Chain(sketch, curves) => given.extend([sketch, curves]),
                            input => {
                                given.extend(field.name.split('.').next());
                                given.extend(input.place_name());
                            }
                        }
                    }
                }
                Kind::Draw(_, steps) => {
                    use crate::drawing::Step::*;
                    for step in steps {
                        match step {
                            Point(name)
                            | Points(name, _)
                            | Distance(name)
                            | Across(name)
                            | Band(name)
                            | Corner(name)
                            | Direction(name) => given.push(name),
                            Vertex(radius, angle) => given.extend([*radius, *angle]),
                        }
                    }
                }
                Kind::Report | Kind::MotionStudy | Kind::MaterialLibrary => {}
            }
            for name_given in &given {
                if !parameters.iter().any(|known| known.name == *name_given)
                    && !is_mentioned(name_given)
                {
                    problems.push(format!("{name} has no parameter {name_given}"));
                }
            }
            for known in parameters.iter().filter(|known| known.is_required) {
                // The adapter makes the plane for these, and finds the place on it.
                let is_filled_in = name.starts_with("annotation.")
                    && ["plane", "at"].contains(&known.name.as_ref())
                    || name == "form.surface" && known.name == "body";
                if !given.contains(&known.name.as_ref()) && known.name != "sides" && !is_filled_in {
                    problems.push(format!("{name} needs {}", known.name));
                }
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));

        let mut missing: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
        let (mut covered, mut total) = (0, 0);
        for command in commands.iter().filter(|command| !command.group.is_empty()) {
            total += 1;
            let name = command.name.as_ref();
            if layout::operation(name).is_some() || BUILT_IN.contains(&name) {
                covered += 1;
            } else {
                missing.entry(&command.group).or_default().push(name);
            }
        }
        let mut report = format!(
            "# SolidCraft tools in Zee\n\n\
             Written by `test_the_tools_fit_the_engine`. Set `ZEE_UPDATE_COVERAGE=1` to write it \
             again.\n\n\
             Zee has {covered} of the {total} commands that SolidCraft shows on its own toolbar. \
             These are missing:\n"
        );
        for (group, names) in missing {
            report.push_str(&format!("\n## {group}\n\n"));
            for name in names {
                report.push_str(&format!("- `{name}`\n"));
            }
        }
        let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec/docs/solidcraft-coverage.md");
        if std::env::var_os("ZEE_UPDATE_COVERAGE").is_some() {
            std::fs::write(&file, &report).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), report);
    }

    fn extent_of(vertices: &[engineering_workbench::camera::Vertex]) -> [Vector; 2] {
        let places = vertices.iter().map(|vertex| vertex.position);
        places.fold([[f32::MAX; 3], [f32::MIN; 3]], |[low, high], place| {
            [
                std::array::from_fn(|axis| low[axis].min(place[axis])),
                std::array::from_fn(|axis| high[axis].max(place[axis])),
            ]
        })
    }

    fn is_near(one: [Vector; 2], other: [Vector; 2], most: f32) -> bool {
        let pairs = one.iter().flatten().zip(other.iter().flatten());
        pairs
            .into_iter()
            .all(|(one, other)| (one - other).abs() < most)
    }

    #[gpui::test]
    async fn test_a_freeform_shape_follows_its_cage(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.run("form.prototype.create");
        part.wait_for_form();
        part.confirm();
        part.wait_until("the cage shows", |canvas, _| {
            canvas.cage_counts() == Some([26, 24, 0])
        });
        part.look_down();
        // The point in the middle of the top.
        part.click([0., 0.]);
        assert_eq!(
            part.canvas.read_with(part.cx, |it, _| it.cage_counts()),
            Some([26, 24, 1])
        );
        let top = part.canvas.read_with(part.cx, |it, _| it.cage_point(2));
        assert_eq!(top, [0., 0., 20.]);
        let [from, to] = [[0., 0.], [6., -4.]].map(|place| part.on_screen(place));
        let (left, none) = (MouseButton::Left, Modifiers::default());
        part.cx.simulate_mouse_down(from, left, none);
        part.cx.simulate_mouse_move(to, left, none);
        part.cx.simulate_mouse_up(to, left, none);
        part.wait_until("the engine has the new place", |canvas, _| {
            canvas.form_history() == Some((true, false))
        });
        let moved = part.canvas.read_with(part.cx, |it, _| it.cage_point(2));
        assert!(is_near([moved; 2], [[6., -4., 20.]; 2], 0.3), "{moved:?}");

        // The face between the middle and a corner, away from both.
        part.act(Undo);
        part.wait_until("the point is back", |canvas, _| {
            canvas.cage_point(2) == [0., 0., 20.] && canvas.form_history() == Some((false, true))
        });
        part.act(menu::Cancel);
        part.click([-10., -10.]);
        assert_eq!(
            part.canvas.read_with(part.cx, |it, _| it.cage_counts()),
            Some([26, 24, 4])
        );
        part.act(Sculpt {
            edit: SculptEdit::Extrude,
        });
        part.wait_until("the face is pulled out", |canvas, _| {
            canvas.cage_counts() == Some([30, 28, 4])
        });
        part.look_from([1., -1., 1.]);
        part.canvas.update(part.cx, |canvas, cx| {
            canvas.start_cage_arrow(Point::default(), cx);
            canvas.move_cage([0., 0., 8.], cx);
            canvas.release_cage(cx);
        });
        part.wait_until("it is pulled further", |canvas, _| {
            canvas.form_history() == Some((true, false)) && canvas.cage_point(26)[2] > 37.
        });

        part.run("solid.box");
        assert!(part.canvas.read_with(part.cx, |it, _| it.form().is_none()));
        let shown = part
            .canvas
            .update(part.cx, |canvas, _| canvas.sculpted_part());
        let expected = extent_of(&shown.unwrap().vertices);
        part.act(Sculpt {
            edit: SculptEdit::Finish,
        });
        part.wait_until("the shape is a body", |canvas, _| {
            !canvas.is_sculpting() && canvas.has_bodies()
        });
        let made = part.canvas.read_with(part.cx, |canvas, _| {
            extent_of(&canvas.part.as_ref().unwrap().vertices)
        });
        assert!(is_near(made, expected, 0.3), "{made:?} and {expected:?}");

        // It can be changed again, or left as it was.
        let step = part.canvas.read_with(part.cx, |canvas, cx| {
            assert!(canvas.has_forms(cx));
            canvas.selected_step.clone().unwrap()
        });
        part.canvas
            .update(part.cx, |canvas, cx| canvas.edit_form(&step, cx));
        part.wait_until("the cage is back", |canvas, _| {
            canvas.cage_counts() == Some([30, 28, 0])
        });
        part.act(Sculpt {
            edit: SculptEdit::Discard,
        });
        part.wait_until("the cage is gone", |canvas, _| !canvas.is_sculpting());
        assert_eq!(part.body_count(), 1);
        part.act(Undo);
        part.wait_until("the body is gone", |canvas, _| !canvas.has_bodies());
    }

    #[gpui::test]
    async fn test_faces_and_curves_become_freeform(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let sides = json!({ "length": 20, "width": 20, "height": 10, "corner": [0, 0, 0] });
        part.change("solid.box", sides);
        part.look_down();
        for (command, count) in [("form.surface", 9), ("form.edit_face", 4)] {
            part.run(command);
            part.wait_for_form();
            part.click_place([13., 7., 10.]);
            part.confirm();
            part.wait_until(command, |canvas, _| {
                canvas
                    .cage_counts()
                    .is_some_and(|[points, ..]| points == count)
            });
            if command == "form.surface" {
                part.act(Sculpt {
                    edit: SculptEdit::Discard,
                });
                part.wait_until("it is dropped", |canvas, _| !canvas.is_sculpting());
            }
        }
        // One corner of the top goes up, and the box with it.
        part.canvas.update(part.cx, |canvas, cx| {
            canvas.select_cage_point(0);
            canvas.start_cage_arrow(Point::default(), cx);
            canvas.move_cage([0., 0., 4.], cx);
            canvas.release_cage(cx);
        });
        part.act(Sculpt {
            edit: SculptEdit::Finish,
        });
        part.wait_until("the face is changed", |canvas, _| {
            let vertices = &canvas.part.as_ref().unwrap().vertices;
            !canvas.is_sculpting() && (extent_of(vertices)[1][2] - 14.).abs() < 0.1
        });

        sketch_lines(
            &mut part,
            "XY",
            &[&[[40, 0], [60, 0], [60, 20], [40, 20], [40, 0]]],
        );
        for command in ["form.extrude", "form.pipe"] {
            part.run(command);
            part.wait_for_form();
            part.choose("sketch", "Sketch1");
            part.confirm();
            part.wait_until(command, |canvas, _| canvas.is_sculpting());
            part.act(Sculpt {
                edit: SculptEdit::Discard,
            });
            part.wait_until("it is dropped", |canvas, _| !canvas.is_sculpting());
        }
    }

    #[gpui::test]
    async fn test_a_surface_follows_its_control_points(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.use_tool("surface.tspline", &[]);
        part.wait_until("the points show", |canvas, _| {
            canvas.cage_counts().is_some()
        });
        part.look_from([0., -1., 0.5]);
        let index = part.canvas.update(part.cx, |canvas, cx| {
            let index = canvas.select_cage_place([0.; 3]);
            canvas.start_cage_arrow(Point::default(), cx);
            canvas.move_cage([0., 0., 15.], cx);
            canvas.release_cage(cx);
            index
        });
        part.wait_until("the surface has risen", |canvas, _| {
            extent_of(&canvas.part.as_ref().unwrap().vertices)[1][2] > 3.
        });
        part.wait_until("the points are read again", |canvas, _| {
            canvas.cage_point(index)[2] == 15.
        });
        part.act(Undo);
        part.wait_until("the surface is flat again", |canvas, _| {
            extent_of(&canvas.part.as_ref().unwrap().vertices)[1][2] < 0.01
        });
    }

    #[gpui::test]
    async fn test_freeform_shapes_go_to_blender_and_back(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.run("form.prototype.create");
        part.wait_for_form();
        part.confirm();
        part.wait_until("the cage shows", |canvas, _| canvas.is_sculpting());
        part.act(Sculpt {
            edit: SculptEdit::Finish,
        });
        part.wait_until("the shape is a body", |canvas, _| {
            !canvas.is_sculpting() && canvas.has_bodies()
        });
        let folder = tempfile::tempdir().unwrap();
        for is_mesh in [true, false] {
            let file = folder.path().join(format!("shape-{is_mesh}.blend"));
            part.canvas.update(part.cx, |canvas, cx| {
                let settings = json!({ "surface": is_mesh });
                canvas.export_with("form.blend.export", settings, "blend", cx)
            });
            let chosen = file.clone();
            part.cx.simulate_new_path_selection(|_| Some(chosen));
            part.wait_until("the file is written", |canvas, cx| {
                let notice = canvas.design.read(cx).notice_text();
                notice.is_some_and(|notice| notice.contains(&format!("shape-{is_mesh}")))
            });
            assert!(file.metadata().unwrap().len() > 1000);
        }
        part.run("form.blend.import");
        part.wait_for_form();
        part.choose_file(folder.path().join("shape-false.blend"));
        part.confirm();
        part.wait_until("the cage came back", |canvas, _| {
            canvas.cage_counts() == Some([26, 24, 0])
        });
    }

    #[gpui::test]
    async fn test_blends_and_fills_between_bodies(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let sides = json!({ "length": 10, "width": 10, "height": 10, "corner": [0, 0, 0] });
        part.change("solid.box", sides);
        let sides = json!({ "length": 10, "width": 10, "height": 10, "corner": [30, 0, 0] });
        part.change("solid.box", sides);
        part.look_down();
        part.use_tool_with(
            "surface.blend",
            &[("from", &[[10., 5., 10.]]), ("to", &[[30., 5., 10.]])],
        );
        assert_eq!(part.body_count(), 3);

        for x in [0, 5] {
            let sides = json!({ "length": 10, "width": 10, "height": 10, "corner": [x, 20, 0] });
            part.change("solid.box", sides);
        }
        part.use_tool_with(
            "solid.boundary_fill",
            &[
                ("tools", &[[2., 25., 10.], [13., 25., 10.]]),
                ("cells", &[[7.5, 25., 10.]]),
            ],
        );
        assert_eq!(part.body_count(), 6);
        let filled = part.canvas.read_with(part.cx, |canvas, _| {
            let shown = canvas.part.as_ref().unwrap();
            let last = shown.bodies.last().unwrap();
            let corners = shown.indices[last.indices.clone()].iter();
            let sides = corners.map(|corner| shown.vertices[*corner as usize].position[0]);
            sides.fold((f32::MAX, f32::MIN), |(low, high), side| {
                (low.min(side), high.max(side))
            })
        });
        assert_eq!(filled, (5., 10.));
    }

    #[gpui::test]
    async fn test_welds_show_but_cannot_be_picked(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let plate = json!({ "length": 40, "width": 40, "height": 5, "corner": [-20, -20, 0] });
        part.change("solid.box", plate);
        let wall = json!({ "length": 40, "width": 5, "height": 20, "corner": [-20, 0, 5] });
        part.change("solid.box", wall);
        part.look_from([0., -1., 1.]);
        part.use_tool("weld.create", &[[0., -10., 5.], [0., 0., 15.]]);
        part.wait_until("the bead shows", |canvas, _| {
            canvas.part.as_ref().unwrap().beads.len() == 1
        });
        assert_eq!(part.body_count(), 3);
        part.canvas.read_with(part.cx, |canvas, _| {
            let shown = canvas.part.as_ref().unwrap();
            let bead = shown.bodies.iter().position(|it| it.name == shown.beads[0]);
            use engineering_workbench::camera::{Ray, normalized};
            let ray = Ray {
                origin: [0., -50., 56.],
                direction: normalized([0., 1., -1.]),
            };
            let (face, _) = shown.face_at(ray).unwrap();
            assert_ne!(Some(shown.faces[face].body), bead);
        });
        // Without the weld nothing is left of what the picture needed.
        let session = part
            .canvas
            .read_with(part.cx, |canvas, cx| canvas.session(cx).unwrap());
        let welds = session.update(part.cx, |session, cx| {
            session.query("weld.status", json!({}), cx)
        });
        let welds = welds.await.unwrap();
        part.change("weld.delete", json!({ "id": welds["welds"][0]["id"] }));
        part.wait_until("the bead is gone", |canvas, _| {
            canvas.part.as_ref().unwrap().bodies.len() == 2
        });
    }

    #[gpui::test]
    async fn test_variants_have_their_own_sizes(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let sides = json!({ "length": 20, "width": 10, "height": 10, "corner": [0, 0, 0] });
        part.change("solid.box", sides);
        part.run("config.configure");
        part.wait_for_form();
        part.choose("params", "d1");
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("there is a variant", |canvas, _| {
            canvas.variant_names().1.as_deref() == Some("Default")
        });

        part.click_on("variant-add");
        part.wait_until("there is a second variant", |canvas, _| {
            canvas.variant_names().1.as_deref() == Some("Variant 2")
        });
        let length = |canvas: &PartCanvas| {
            let extent = canvas.part.as_ref().unwrap().extent().unwrap();
            extent.max[0] - extent.min[0]
        };
        part.canvas.update_in(part.cx, |canvas, window, cx| {
            canvas.edit_cell(0, window, cx);
        });
        part.cx.simulate_input("35");
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("the variant is longer", |canvas, _| length(canvas) == 35.);
        part.click_on("variant-0");
        part.wait_until("the first is as it was", |canvas, _| {
            length(canvas) == 20. && canvas.variant_names().1.as_deref() == Some("Default")
        });
        part.act(Undo);
        part.wait_until("undo goes back", |canvas, _| length(canvas) == 35.);
        part.act(Undo);
        part.wait_until("the size was one step", |canvas, _| length(canvas) == 20.);
    }

    #[gpui::test]
    async fn test_notes_and_tolerances_stay_on_the_part(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let sides = json!({ "length": 20, "width": 20, "height": 10, "corner": [0, 0, 0] });
        part.change("solid.box", sides);
        part.look_down();
        let labels = |canvas: &PartCanvas| -> Vec<String> {
            let labels = canvas.remark_labels().into_iter();
            labels.map(|(text, _)| text.to_string()).collect()
        };
        for (count, (command, field, typed)) in [
            ("annotation.datum.add", "letters", "A"),
            ("annotation.frame.add", "tolerance_mm", "0.05"),
            ("note.add", "text", "Deburr"),
            ("markup.add", "text", "Too thin?"),
        ]
        .into_iter()
        .enumerate()
        {
            part.run(command);
            part.wait_for_form();
            part.click_place([5., 5., 10.]);
            part.canvas.update_in(part.cx, |canvas, window, cx| {
                let form = canvas.form().unwrap().clone();
                form.update(cx, |form, cx| form.edit_named(field, window, cx));
            });
            part.cx.simulate_input(typed);
            if command != "markup.add" {
                part.wait_for_preview();
            }
            part.confirm();
            part.wait_until(command, |canvas, _| labels(canvas).len() == count + 1);
        }
        part.canvas.read_with(part.cx, |canvas, _| {
            let shown = labels(canvas);
            assert_eq!(shown[0], "Deburr");
            assert!(shown[2].ends_with("0.05"), "{shown:?}");
        });
        part.click_on("remark-review-3");
        part.wait_until("the review is done", |canvas, _| labels(canvas).len() == 3);
        // The face, its plane and the tolerance came in one step each.
        part.act(Undo);
        part.act(Undo);
        part.wait_until("only the datum is left", |canvas, _| {
            labels(canvas) == ["A"]
        });
    }

    #[gpui::test]
    async fn test_images_and_scans_lie_in_the_part(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let elsewhere = tempfile::tempdir().unwrap();
        let image = elsewhere.path().join("photo.png");
        std::fs::write(&image, crate::pictures::tests::two_pixels()).unwrap();
        let sides = json!({ "length": 40, "width": 30, "height": 10, "corner": [0, 0, 0] });
        part.change("solid.box", sides);
        part.look_down();
        let shown = |canvas: &PartCanvas| canvas.part.clone().unwrap();

        part.run("canvas.decal");
        part.wait_for_form();
        part.choose_file(image.clone());
        part.click_place([20., 15., 10.]);
        part.wait_for_preview();
        part.confirm();
        part.wait_until("the decal shows", |canvas, _| {
            let part = shown(canvas);
            let corners = part.pictures.first().and_then(|picture| picture.corners);
            corners
                == Some([
                    [10., 10., 10.],
                    [30., 10., 10.],
                    [30., 20., 10.],
                    [10., 20., 10.],
                ])
        });
        part.change(
            "canvas.insert",
            json!({ "path": image, "plane": "XZ", "width": 60 }),
        );
        part.wait_until("the image stands up", |canvas, _| {
            let part = shown(canvas);
            let corners = part.pictures.get(1).and_then(|picture| picture.corners);
            corners.is_some_and(|corners| corners[2] == [30., 0., 15.])
        });
        part.click_on("picture-visible-1");
        part.wait_until("the image is hidden", |canvas, _| {
            !shown(canvas).pictures[1].is_visible
        });
        // The face moves, and the decal with it.
        part.change(
            "parameters.change",
            json!({ "name": "d3", "expression": "25" }),
        );
        part.wait_until("the decal follows", |canvas, _| {
            shown(canvas).pictures[0].corners.unwrap()[0][2] == 25.
        });

        let scan = elsewhere.path().join("scan.xyz");
        std::fs::write(&scan, "50 0 40\n70 0 40\n50 20 40\n60 5 40\n").unwrap();
        part.change("pointcloud.insert", json!({ "path": scan }));
        part.wait_until("the scan shows", |canvas, _| {
            shown(canvas).clouds.len() == 1
        });
        part.look_down();
        part.run("scan.align");
        part.wait_for_form();
        part.choose("cloud", "scan");
        for (name, places) in [
            (
                "plane.points",
                &[[50., 0., 40.], [70., 0., 40.], [50., 20., 40.]][..],
            ),
            ("origin", &[[50., 0., 40.]]),
            ("direction.from", &[[50., 0., 40.]]),
            ("direction.to", &[[70., 0., 40.]]),
        ] {
            part.canvas.update(part.cx, |canvas, cx| {
                let form = canvas.form().unwrap().clone();
                form.update(cx, |form, _| form.pick_for(name));
            });
            for place in places {
                part.click_place(*place);
            }
        }
        part.wait_for_preview();
        part.confirm();
        part.wait_until("the scan lies on the ground", |canvas, _| {
            let part = shown(canvas);
            let corners: Vec<_> = part.clouds[0].corners().collect();
            let near = |one: Vector, other: Vector| {
                one.iter()
                    .zip(other)
                    .all(|(one, other)| (one - other).abs() < 0.01)
            };
            near(corners[0], [0.; 3]) && near(corners[7], [20., 20., 0.])
        });
        part.change("canvas.delete", json!({ "canvas": "Canvas1" }));
        part.wait_until("the image is gone", |canvas, _| {
            shown(canvas).pictures.len() == 1
        });
    }

    #[gpui::test]
    async fn test_analyses_show_on_the_part(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let cylinder = json!({ "radius": 10, "height": 20 });
        part.change("solid.cylinder", cylinder);
        part.look_down();
        let rows =
            |canvas: &PartCanvas| -> Vec<(String, String)> { canvas.report_lines().to_vec() };

        part.run(layout::SURFACE_TYPES);
        part.wait_until("the faces have colors", |canvas, _| {
            canvas.report_colors(canvas.part.as_ref().unwrap()).len() == 3
        });
        part.canvas.read_with(part.cx, |canvas, _| {
            let expected = [("Cylinder", "1, blue"), ("Plane", "2, orange")];
            let expected = expected.map(|(name, count)| (name.to_owned(), count.to_owned()));
            assert_eq!(rows(canvas), expected);
        });

        part.run(layout::ACCESSIBILITY);
        part.wait_for_form();
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("the reach is known", |canvas, _| {
            canvas.report_verdict().is_some()
        });
        part.canvas.read_with(part.cx, |canvas, _| {
            let verdict = canvas.report_verdict().unwrap();
            assert_eq!(verdict.text, "1 face is out of reach from there.");
        });

        for (command, field, place) in [
            ("inspect.curvature_comb", "edges", [10., 0., 20.]),
            ("inspect.isocurve", "faces", [2., 2., 20.]),
        ] {
            part.run(command);
            part.wait_for_form();
            part.canvas.update(part.cx, |canvas, cx| {
                let form = canvas.form().unwrap().clone();
                form.update(cx, |form, _| form.pick_for(field));
            });
            part.click_place(place);
            part.cx.dispatch_action(menu::Confirm);
            part.wait_until(command, |canvas, _| {
                canvas.form().is_none() && !canvas.report_curves().is_empty()
            });
        }
    }

    #[gpui::test]
    async fn test_clicks_are_drawn_to_exact_places(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let size = json!({ "length": 60, "width": 40, "height": 20 });
        let on_top = json!({ "plane": { "face": [5, 5, 20] }, "project_edges": false });
        part.change("solid.box", size);
        part.change("sketch.create", on_top.clone());
        for points in [[[-10, 7], [25, 7]], [[13, -8], [13, 15]]] {
            part.change("sketch.line", json!({ "points": points }));
        }
        part.change("sketch.finish", json!({}));
        part.wait_until("there are two lines on the box", |canvas, _| {
            let part = canvas.part.as_ref().unwrap();
            part.sketches.first().is_some_and(|it| it.curves.len() == 2)
        });
        let (plane, max) = part.canvas.read_with(part.cx, |canvas, _| {
            let part = canvas.part.as_ref().unwrap();
            (part.sketches[0].plane, part.extent().unwrap().max)
        });
        let crossing = plane.point_at([13., 7.]);
        part.look_down();
        let near = |place: Vector| [place[0] - 0.4, place[1] - 0.3];

        part.run("solid.hole");
        part.wait_for_form();
        let picked = |canvas: &PartCanvas, cx: &App| {
            let form = canvas.form().unwrap().read(cx);
            form.picks().next().map(|pick| match pick.item {
                crate::picking::PickedItem::Face { point, snap, .. } => (point, snap),
                _ => panic!("the hole is not on a face"),
            })
        };
        for (place, title) in [
            (max, Some("Corner")),
            (crossing, Some("Intersection")),
            ([max[0] - 5., max[1] - 5., max[2]], None),
            (crossing, Some("Intersection")),
        ] {
            let at = part.on_screen(near(place));
            part.cx.simulate_mouse_move(at, None, Modifiers::default());
            part.cx.run_until_parked();
            let shown = part
                .canvas
                .read_with(part.cx, |canvas, _| canvas.shown_snap());
            assert_eq!(shown.map(|snap| snap.title), title);
            part.click(near(place));
            let (point, snap) = part.canvas.read_with(part.cx, picked).unwrap();
            assert_eq!(snap, title);
            let is_exact = (0..3).all(|side| (point[side] - place[side]).abs() < 1e-3);
            assert_eq!(is_exact, title.is_some(), "{point:?}");
        }
        part.wait_for_preview();
        part.confirm();
        part.wait_until("there is a hole", |canvas, _| {
            canvas.part.as_ref().unwrap().faces.len() > 6
        });

        // A line drawn on the same face can start at the corner of the box.
        part.change("sketch.create", on_top);
        part.wait_until("the sketch is open", |canvas, _| {
            canvas.part.as_ref().unwrap().active_sketch.is_some()
        });
        for place in [max, crossing] {
            let snap = part.canvas.read_with(part.cx, |canvas, _| {
                let part = canvas.part.as_ref().unwrap();
                let plane = part.active_sketch.as_ref().unwrap().plane;
                let near = plane.position_of(place).map(|side| f64::from(side) - 0.3);
                part.snap_in_sketch(near, 1.)
            });
            let point = snap.unwrap().point;
            let is_exact = (0..3).all(|side| (point[side] - place[side]).abs() < 1e-3);
            assert!(is_exact, "{point:?}");
        }
    }

    /// Opens the Hole tool on a plate of 60 by 40 and clicks a place on it.
    async fn start_hole(part: &mut TestPart<'_>, place: [f32; 2]) {
        part.change(
            "solid.box",
            json!({ "length": 60, "width": 40, "height": 20, "corner": [0, 0, 0] }),
        );
        part.look_down();
        part.run("solid.hole");
        part.wait_for_form();
        part.click(place);
    }

    fn hole_arguments(part: &mut TestPart<'_>) -> Value {
        part.canvas.read_with(part.cx, |canvas, cx| {
            canvas.form().unwrap().read(cx).arguments(cx).unwrap()
        })
    }

    async fn holes(part: &mut TestPart<'_>) -> Value {
        let session = part
            .canvas
            .read_with(part.cx, |canvas, cx| canvas.session(cx).unwrap());
        let holes = session.update(part.cx, |session, cx| {
            session.query_as::<Value>("inspect.holes", json!({}), cx)
        });
        holes.await.unwrap()["holes"].take()
    }

    #[gpui::test]
    async fn test_measures_a_hole_from_edges(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        start_hole(&mut part, [31., 22.]).await;

        let pick_for = |part: &mut TestPart<'_>, name: &str| {
            part.canvas.update(part.cx, |canvas, cx| {
                let form = canvas.form().unwrap().clone();
                form.update(cx, |form, _| form.pick_for(name));
            });
        };
        pick_for(&mut part, "references.0.edge");
        part.click([59.7, 12.]);
        let distance = |part: &mut TestPart<'_>, index: usize| {
            let arguments = hole_arguments(part);
            arguments["references"][index]["distance"].as_f64().unwrap()
        };
        assert!((distance(&mut part, 0) - 29.).abs() < 0.3);

        // The distance is open for typing, and the next click takes an edge.
        part.cx.simulate_input("12.5");
        part.click([20., 39.7]);
        part.cx.simulate_input("8");
        assert_eq!(distance(&mut part, 0), 12.5);
        assert_eq!(distance(&mut part, 1), 8.);
        part.wait_for_preview();
        part.confirm();
        let made = holes(&mut part).await;
        assert_eq!(made[0]["center"], json!([47.5, 32.0, 20.0]));

        // From a corner, the distances go into the face and not off it.
        part.run("solid.hole");
        part.wait_for_form();
        part.click([0.3, 0.3]);
        pick_for(&mut part, "references.0.edge");
        part.click([0.3, 20.]);
        part.cx.simulate_input("6");
        part.click([30., 0.3]);
        part.cx.simulate_input("7");
        part.wait_for_preview();
        let place = part.canvas.read_with(part.cx, |canvas, cx| {
            let form = canvas.form().unwrap().read(cx);
            form.picks().next().unwrap().item.clone()
        });
        let crate::picking::PickedItem::Face { point, .. } = place else {
            panic!("the hole is not on a face");
        };
        assert!((point[0] - 6.).abs() < 1e-3, "{point:?}");
        part.confirm();
        let made = holes(&mut part).await;
        let centers: Vec<_> = made.as_array().unwrap().iter().collect();
        assert!(
            centers
                .iter()
                .any(|hole| hole["center"] == json!([6.0, 7.0, 20.0])),
            "{made}"
        );
    }

    #[gpui::test]
    async fn test_makes_holes_and_threads_of_standard_sizes(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        start_hole(&mut part, [15., 20.]).await;
        part.choose("clearance", "M8");
        part.choose("fit", "close");
        part.choose("head", "ISO 4762");
        part.wait_for_preview();
        part.confirm();
        let made = holes(&mut part).await;
        assert_eq!(made[0]["diameter"], 8.4);
        assert_eq!(made[0]["counterbore"]["diameter"], 14.0);

        part.run("solid.hole");
        part.wait_for_form();
        part.click([45., 20.]);
        part.choose("hole", "tapped");
        part.choose("thread", "M8x1");
        assert!(hole_arguments(&mut part).get("clearance").is_none());
        part.wait_for_preview();
        part.confirm();
        let made = holes(&mut part).await;
        let tapped = made.as_array().unwrap().iter();
        let tapped: Vec<_> = tapped.filter(|hole| !hole["thread"].is_null()).collect();
        assert_eq!(tapped.len(), 1, "{made}");
        assert_eq!(tapped[0]["diameter"], 7.0);
        assert_eq!(tapped[0]["thread"]["designation"], "M8x1");
        assert_eq!(tapped[0]["thread"]["class"], "6H");

        // Without the standards, the tools take what a person types.
        part.cx.update(|_, cx| {
            <settings::SettingsStore as gpui::UpdateGlobal>::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    let content = content.mechanical_cad.get_or_insert_default();
                    content.iso_holes = Some(false);
                });
            });
        });
        part.run("solid.hole");
        part.wait_for_form();
        part.click([30., 10.]);
        let arguments = hole_arguments(&mut part);
        assert_eq!(arguments["diameter"], 5);
        assert!(arguments.get("clearance").is_none());
    }

    #[gpui::test]
    async fn test_every_standard_size_exists(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let size = json!({ "length": 200, "width": 200, "height": 80, "corner": [0, 0, 0] });
        part.change("solid.box", size);
        let session = part
            .canvas
            .read_with(part.cx, |canvas, cx| canvas.session(cx).unwrap());
        let screws = crate::standards::SCREWS.iter();
        let screws = screws.map(|size| json!({ "clearance": size, "fit": "normal" }));
        let classes = crate::standards::HOLE_CLASSES.iter().cycle();
        let threads = crate::standards::THREADS.iter().zip(classes);
        let threads = threads.map(|(size, class)| json!({ "thread": size, "thread_class": class }));
        for mut hole in screws.chain(threads) {
            hole["position"] = json!([100, 100, 80]);
            let made = session.update(part.cx, |session, cx| {
                session.preview("solid.hole", hole.clone(), crate::part::Part::read, cx)
            });
            if let Err(error) = made.await {
                panic!("{hole}: {error}");
            }
        }

        let shaft = json!({ "diameter": 8, "height": 30, "base": [300, 0, 0] });
        part.change("solid.cylinder", shaft);
        for (class, fits) in [("6g", true), ("6H", false)] {
            let thread = json!({ "face": [304, 0, 12], "designation": "M8", "class": class });
            let made = session.update(part.cx, |session, cx| {
                session.preview("solid.thread", thread, crate::part::Part::read, cx)
            });
            assert_eq!(made.await.is_ok(), fits, "{class}");
        }
    }

    #[gpui::test]
    async fn test_picks_what_a_tool_needs_on_the_part(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.run("solid.box");
        part.wait_for_form();
        part.wait_for_preview();
        part.confirm();
        part.wait_until("there is a box", |canvas, _| {
            canvas.part.as_ref().unwrap().faces.len() == 6
        });
        let (min, max) = part.canvas.read_with(part.cx, |canvas, _| {
            let extent = canvas.part.as_ref().unwrap().extent().unwrap();
            (extent.min, extent.max)
        });
        let middle = [(min[0] + max[0]) / 2., (min[1] + max[1]) / 2.];

        // An edge that was selected first goes into the form.
        part.look_down();
        part.click([max[0] - 0.4, middle[1]]);
        part.run("solid.fillet");
        part.wait_for_form();
        part.wait_for_preview();
        part.cx.dispatch_action(menu::Cancel);
        part.wait_until("the form is closed", |canvas, _| canvas.form().is_none());
        assert_eq!(part.face_count(), 6);

        part.run("solid.fillet");
        part.wait_for_form();
        part.click([max[0] - 0.4, middle[1]]);
        part.click([min[0] + 0.4, middle[1]]);
        part.wait_for_preview();
        part.confirm();
        part.wait_until("two edges are round", |canvas, _| {
            canvas.part.as_ref().unwrap().faces.len() == 8
        });

        part.run("solid.hole");
        part.wait_for_form();
        part.click(middle);
        part.wait_for_preview();
        part.confirm();
        part.wait_until("there is a hole", |canvas, _| {
            canvas.part.as_ref().unwrap().faces.len() > 8
        });

        // A wrong value says why, and nothing changes.
        let before = part.face_count();
        part.look_down();
        part.run("solid.shell");
        part.wait_for_form();
        part.click([middle[0], max[1] - 4.]);
        part.canvas.update_in(part.cx, |canvas, window, cx| {
            let form = canvas.form().unwrap().clone();
            form.update(cx, |form, cx| form.edit_named("thickness", window, cx));
        });
        part.cx.run_until_parked();
        part.cx.simulate_input("500");
        part.cx.run_until_parked();
        part.cx.executor().advance_clock(Duration::from_millis(200));
        part.wait_until("the engine refuses", |canvas, cx| {
            let form = canvas.form().unwrap().read(cx);
            form.refusal.is_some()
        });
        assert_eq!(part.face_count(), before);
    }

    #[gpui::test]
    async fn test_asks_whether_touching_pieces_become_one_body(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let body_count = |canvas: &PartCanvas| canvas.part.as_ref().unwrap().bodies.len();
        // The second block shares a side with the first one.
        for (corners, bodies) in [
            ([[-20., -10.], [0., 10.]], 1),
            ([[0., -10.], [20., 10.]], 2),
        ] {
            part.act(Sketch);
            part.wait_until("a sketch is open", |canvas, _| {
                canvas.active_plane().is_some()
            });
            part.drag_rectangle(corners);
            part.act(Extrude);
            part.wait_for_preview();
            let arguments = part.canvas.read_with(part.cx, |canvas, cx| {
                canvas.form().unwrap().read(cx).arguments(cx).unwrap()
            });
            assert_eq!(arguments["operation"], "new");
            if bodies == 2 {
                for choice in ["choice-join", "choice-new_component", "choice-new"] {
                    part.click_on(choice);
                }
            }
            part.wait_for_preview();
            part.confirm();
            part.wait_until("there is another body", |canvas, _| {
                body_count(canvas) == bodies
            });
        }
        part.act(Undo);
        part.wait_until("the second body is gone", |canvas, _| {
            body_count(canvas) == 1 && canvas.part.as_ref().unwrap().sketches.len() == 1
        });

        // The same sketch again, from its own menu, but joined.
        part.look_down();
        part.right_click([20., 0.]);
        part.click_on("MENU_ITEM-Extrude");
        part.wait_for_preview();
        part.click_on("choice-join");
        part.wait_for_preview();
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(canvas.tools.preview.as_ref().unwrap().bodies.len(), 1);
        });
        part.confirm();
        part.wait_until("the body is longer", |canvas, _| {
            let part = canvas.part.as_ref().unwrap();
            body_count(canvas) == 1 && part.extent().unwrap().max[0] == 20.
        });

        // A piece that touches nothing cannot really join, and the engine says so.
        part.act(Sketch);
        part.wait_until("a sketch is open", |canvas, _| {
            canvas.active_plane().is_some()
        });
        part.drag_rectangle([[30., -10.], [40., 10.]]);
        part.act(Extrude);
        part.wait_for_preview();
        part.click_on("choice-join");
        part.wait_for_preview();
        part.confirm();
        part.wait_until("the warning shows", |canvas, cx| {
            let notice = canvas.design.read(cx).notice_text();
            notice.is_some_and(|notice| notice.contains("doesn't touch"))
        });
    }

    #[gpui::test]
    async fn test_right_click_offers_what_fits(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        for corner in [0, 40] {
            let commands = json!({ "commands": [
                { "command": "sketch.create", "params": { "plane": "XY" } },
                { "command": "sketch.rectangle.two_point",
                  "params": { "p0": [corner, 0], "p1": [corner + 20, 20] } },
                { "command": "solid.extrude", "params": { "distance": 10 } },
            ] });
            part.change("batch", commands);
        }
        let body_count = |canvas: &PartCanvas| canvas.part.as_ref().unwrap().bodies.len();
        part.wait_until("there are two bodies", |canvas, _| body_count(canvas) == 2);
        part.look_down();

        // A drag with the right button turns the view and opens nothing.
        let from = part.on_screen([10., 10.]);
        let (right, none) = (MouseButton::Right, Modifiers::default());
        let before = part.canvas.read_with(part.cx, |canvas, _| canvas.camera);
        part.cx.simulate_mouse_down(from, right, none);
        part.cx
            .simulate_mouse_move(from + point(px(40.), px(10.)), right, none);
        part.cx
            .simulate_mouse_up(from + point(px(40.), px(10.)), right, none);
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_ne!(canvas.camera, before);
            assert!(canvas.item_menu.is_none());
        });
        part.look_down();

        part.right_click([10., 10.]);
        assert!(!part.shows("MENU_ITEM-Fillet"));
        for entry in ["Sketch on Face", "Press Pull", "Rename Body"] {
            assert!(part.shows_entry(entry), "{entry} is missing");
        }
        part.click_on("MENU_ITEM-Hide Body1");
        part.wait_until("the first body is hidden", |canvas, _| {
            body_count(canvas) == 1
        });
        part.right_click([-20., -20.]);
        part.click_on("MENU_ITEM-Show All Bodies");
        part.wait_until("both bodies show", |canvas, _| body_count(canvas) == 2);
        part.right_click([50., 10.]);
        part.click_on("MENU_ITEM-Show Only Body2");
        part.wait_until("the other body is hidden", |canvas, _| {
            let bodies = &canvas.part.as_ref().unwrap().bodies;
            bodies.len() == 1 && bodies[0].name == "Body2"
        });
        part.act(Undo);
        part.wait_until("both bodies show again", |canvas, _| {
            body_count(canvas) == 2
        });

        part.right_click([19.6, 10.]);
        part.click_on("MENU_ITEM-Fillet");
        part.wait_for_preview();
        part.confirm();
        part.wait_until("the edge is round", |canvas, _| {
            canvas.part.as_ref().unwrap().faces.len() == 13
        });

        part.right_click([10., 10.]);
        part.click_on("MENU_ITEM-Rename Body");
        part.wait_for_form();
        part.cx.simulate_input("Base");
        part.confirm();
        part.wait_until("the body has its name", |canvas, _| {
            let bodies = &canvas.part.as_ref().unwrap().bodies;
            bodies.iter().any(|body| body.name == "Base")
        });

        // Looking straight at a face puts the point that was clicked in front.
        part.canvas.update(part.cx, |canvas, cx| {
            let camera = canvas.camera.as_mut().unwrap();
            camera.orbit(point(px(3.), px(3.)));
            cx.notify();
        });
        part.cx.run_until_parked();
        let middle = part
            .canvas
            .read_with(part.cx, |canvas, _| canvas.bounds.center());
        part.canvas.update_in(part.cx, |canvas, window, cx| {
            let camera = canvas.camera.as_mut().unwrap();
            camera.target = [10., 10., 10.];
            canvas.open_item_menu(middle, window, cx);
        });
        part.cx.run_until_parked();
        part.click_on("MENU_ITEM-Look Straight At");
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(canvas.camera.unwrap().back(), [0., 0., 1.]);
        });

        // The steps of the history have a menu too.
        let step = part.cx.debug_bounds("history-step-1").unwrap().center();
        part.cx.simulate_mouse_down(step, right, none);
        part.cx.simulate_mouse_up(step, right, none);
        part.click_on("MENU_ITEM-Suppress");
        part.wait_until("the step is off", |canvas, _| body_count(canvas) == 1);
        part.cx.simulate_mouse_down(step, right, none);
        part.cx.simulate_mouse_up(step, right, none);
        part.click_on("MENU_ITEM-Turn On Again");
        part.wait_until("the step is on", |canvas, _| body_count(canvas) == 2);
    }

    #[gpui::test]
    async fn test_the_side_panel_makes_way(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let width = |part: &mut TestPart| {
            part.cx.run_until_parked();
            part.canvas
                .read_with(part.cx, |canvas, _| canvas.bounds.size.width)
        };
        let narrow = width(&mut part);
        assert!(part.shows("design-panel"));
        part.click_on("toggle-panel");
        assert!(!part.shows("design-panel"));
        assert!(width(&mut part) > narrow + px(200.));

        // A tool that asks for something shows it all the same.
        part.run("solid.box");
        part.wait_for_form();
        assert!(part.shows("design-panel"));
        part.click_on("toggle-panel");
        assert!(!part.shows("design-panel"));
        part.act(TogglePanel);
        part.cx.run_until_parked();
        assert!(part.shows("design-panel"));
        part.act(menu::Cancel);
        part.wait_until("the form is closed", |canvas, _| canvas.form().is_none());
        assert_eq!(width(&mut part), narrow);
    }

    #[gpui::test]
    async fn test_draws_and_changes_a_sketch(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.act(Sketch);
        part.wait_until("a sketch is open", |canvas, _| {
            canvas.active_plane().is_some()
        });
        part.run("sketch.line");
        for corner in [[-10., -10.], [10., -10.], [0., 10.], [-10., -10.]] {
            part.click(corner);
        }
        let curve_count = |canvas: &PartCanvas| {
            let sketch = canvas.active_sketch();
            sketch.map_or(0, |sketch| sketch.curves.len())
        };
        part.wait_until("there is a triangle", |canvas, _| curve_count(canvas) == 3);
        part.run("sketch.circle.center");
        part.click([0., -4.]);
        part.click([4., -4.]);
        part.wait_until("there is a circle", |canvas, _| curve_count(canvas) == 4);
        part.act(menu::Cancel);

        part.run("sketch.dimension");
        part.wait_for_form();
        part.click([4., -4.]);
        part.wait_for_preview();
        part.confirm();
        part.wait_until("there is a dimension", |canvas, _| {
            canvas.active_sketch().unwrap().dimensions.len() == 1
        });
        let name = part.canvas.read_with(part.cx, |canvas, _| {
            canvas.active_sketch().unwrap().dimensions[0]
                .parameter
                .clone()
        });
        part.change(
            "parameters.change",
            json!({ "name": name.as_ref(), "expression": "8" }),
        );

        // The third side of the triangle goes, with a click and a key.
        part.click([0., -10.]);
        part.act(DeleteSelection);
        part.wait_until("the line is gone", |canvas, _| curve_count(canvas) == 3);
        part.act(Undo);
        part.wait_until("the line is back", |canvas, _| curve_count(canvas) == 4);

        part.act(Extrude);
        part.wait_for_preview();
        part.confirm();
        part.wait_until("there is a prism with a hole", |canvas, _| {
            canvas.part.as_ref().unwrap().faces.len() == 6
        });
    }

    /// How far the points of one line are at most from another line.
    fn farthest(points: &[Position], lines: &[Vec<Position>]) -> f64 {
        let to_segment = |point: Position, ends: &[Position]| {
            let along = [ends[1][0] - ends[0][0], ends[1][1] - ends[0][1]];
            let to = [point[0] - ends[0][0], point[1] - ends[0][1]];
            let length = (along[0].powi(2) + along[1].powi(2)).max(f64::MIN_POSITIVE);
            let share = ((to[0] * along[0] + to[1] * along[1]) / length).clamp(0., 1.);
            (to[0] - along[0] * share).hypot(to[1] - along[1] * share)
        };
        let nearest = |point: &Position| {
            lines
                .iter()
                .flat_map(|line| line.windows(2))
                .map(|ends| to_segment(*point, ends))
                .fold(f64::INFINITY, f64::min)
        };
        points.iter().map(nearest).fold(0., f64::max)
    }

    fn drawn(canvas: &PartCanvas) -> Vec<&SketchCurve> {
        let sketch = canvas.active_sketch();
        sketch.map_or_else(Vec::new, |sketch| sketch.curves.iter().collect())
    }

    #[gpui::test]
    async fn test_shapes_become_what_was_shown(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.act(Sketch);
        part.wait_until("a sketch is open", |canvas, _| {
            canvas.active_plane().is_some()
        });
        let shapes: [(&'static str, &[[f32; 2]]); 12] = [
            ("sketch.line.midpoint", &[[0., 0.], [20., 10.]]),
            (
                "sketch.rectangle.rounded",
                &[[-20., 10.], [20., -10.], [20., -4.]],
            ),
            (
                "sketch.rectangle.edge_center",
                &[[0., 0.], [10., 10.], [30., -10.]],
            ),
            ("sketch.polygon.circumscribed", &[[0., 0.], [10., 20.]]),
            ("sketch.polygon.edge", &[[20., 0.], [0., 10.]]),
            ("sketch.slot.overall", &[[-20., 0.], [20., 10.], [0., 20.]]),
            (
                "sketch.slot.center_point",
                &[[0., 0.], [20., 10.], [0., 10.]],
            ),
            (
                "sketch.slot.arc_three_point",
                &[[20., 0.], [-20., 0.], [0., -10.], [0., -20.]],
            ),
            (
                "sketch.slot.arc_center",
                &[[0., 0.], [20., 0.], [-10., -10.], [0., 30.]],
            ),
            ("sketch.conic", &[[-20., 0.], [20., 0.], [0., 30.]]),
            (
                "sketch.spline.control_point_5",
                &[
                    [-30., 0.],
                    [-20., 20.],
                    [-10., -20.],
                    [10., 20.],
                    [20., 0.],
                    [30., 10.],
                    [40., 0.],
                ],
            ),
            ("sketch.construction_line", &[[0., 0.], [20., 10.]]),
        ];
        for (command, points) in shapes {
            part.run(command);
            let (last, first) = points.split_last().unwrap();
            for point in first {
                part.click(*point);
            }
            let at = part.on_screen(*last);
            part.cx.simulate_mouse_move(at, None, Modifiers::default());
            let shown = part.canvas.read_with(part.cx, |canvas, _| {
                canvas.tools.drawing.as_ref().unwrap().outline()
            });
            part.click(*last);
            part.cx.dispatch_action(menu::Confirm);
            part.wait_until(command, |canvas, _| !drawn(canvas).is_empty());
            part.canvas.read_with(part.cx, |canvas, _| {
                // A rounded rectangle also has a diagonal that only helps.
                let is_line = command == "sketch.construction_line";
                let curves = drawn(canvas).into_iter();
                let curves: Vec<_> = curves
                    .filter(|curve| curve.is_construction == is_line)
                    .map(|curve| curve.points.clone())
                    .collect();
                assert!(!curves.is_empty(), "{command} drew nothing");
                let beyond = farthest(&curves.concat(), std::slice::from_ref(&shown));
                assert!(beyond < 0.1, "{command} is {beyond} mm off what was shown");
                let missing = farthest(&shown, &curves);
                assert!(
                    missing < 0.1,
                    "{command} lacks what was shown, by {missing} mm"
                );
            });
            part.act(menu::Cancel);
            part.act(Undo);
            part.wait_until("the sketch is empty again", |canvas, _| {
                drawn(canvas).is_empty()
            });
        }
    }

    #[gpui::test]
    async fn test_tools_that_pick_curves_and_places(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.act(Sketch);
        part.wait_until("a sketch is open", |canvas, _| {
            canvas.active_plane().is_some()
        });
        let line = |from: [i32; 2], to: [i32; 2]| json!({ "command": "sketch.line", "params": { "points": [from, to] } });
        let circle = |at: [i32; 2]| {
            json!({
                "command": "sketch.circle.center",
                "params": { "center": at, "radius": 10 }
            })
        };
        let commands = [
            line([0, 0], [40, 0]),
            line([0, 0], [0, 40]),
            line([40, 0], [0, 40]),
            circle([-30, 0]),
            circle([-30, -30]),
        ];
        part.change("batch", json!({ "commands": commands }));
        let first = part
            .canvas
            .read_with(part.cx, |canvas, _| drawn(canvas).len());
        assert_eq!(first, 5);

        // The command, the clicks, whether it waits for Enter, and how many
        // curves come.
        let tools: [(&'static str, &[[f32; 2]], bool, usize); 12] = [
            ("sketch.arc.tangent", &[[40., 0.], [50., 10.]], false, 1),
            (
                "sketch.circle.two_tangent",
                &[[30., 0.], [0., 30.], [6., 6.]],
                true,
                1,
            ),
            (
                "sketch.circle.three_tangent",
                &[[30., 0.], [0., 30.], [20., 20.], [10., 10.]],
                false,
                1,
            ),
            (
                "sketch.construction_line.parallel",
                &[[30., 0.], [10., 20.]],
                false,
                1,
            ),
            (
                "sketch.construction_line.perpendicular",
                &[[30., 0.], [10., 20.]],
                false,
                1,
            ),
            ("sketch.construction_line.angle", &[[10., 20.]], true, 1),
            (
                "sketch.construction_line.tangent_external",
                &[[-30., 10.], [-10., 20.]],
                false,
                1,
            ),
            (
                "sketch.construction_line.tangent_at",
                &[[-30., 10.]],
                false,
                1,
            ),
            (
                "sketch.construction_line.tangent_two",
                &[[-40., 0.], [-40., -30.], [-50., -10.]],
                false,
                1,
            ),
            (
                "sketch.construction_line.bisector",
                &[[30., 0.], [0., 30.], [10., 10.]],
                false,
                1,
            ),
            ("sketch.crosshairs", &[], false, 2),
            ("sketch.equation_curve", &[], true, 1),
        ];
        for (command, clicks, waits, added) in tools {
            part.run(command);
            if !clicks.is_empty() {
                part.wait_for_form();
            }
            for click in clicks {
                part.click(*click);
            }
            if waits {
                part.wait_for_preview();
                part.confirm();
            }
            part.wait_until(command, |canvas, _| drawn(canvas).len() == first + added);
            part.act(menu::Cancel);
            part.act(menu::Cancel);
            part.act(Undo);
            part.wait_until("the curves are as before", |canvas, _| {
                drawn(canvas).len() == first
            });
        }

        // Tools with sizes at a corner, and one with a file.
        for command in [
            "sketch.chamfer.two_distance",
            "sketch.chamfer.distance_angle",
            "sketch.insert_airfoil",
        ] {
            part.run(command);
            part.wait_for_form();
            if command == "sketch.insert_airfoil" {
                let file = part.file.with_file_name("foil.dat");
                std::fs::write(&file, "Foil\n1 0\n0.5 0.06\n0 0\n0.5 -0.06\n1 0\n").unwrap();
                let form = part
                    .canvas
                    .read_with(part.cx, |canvas, _| canvas.form().unwrap().clone());
                form.update(part.cx, |form, cx| {
                    form.choose("path", file.to_string_lossy().into_owned());
                    cx.notify();
                });
            } else {
                part.click([40., 0.]);
            }
            part.wait_for_preview();
            part.confirm();
            part.wait_until(command, |canvas, _| drawn(canvas).len() == first + 1);
            part.act(Undo);
            part.wait_until("the curves are as before", |canvas, _| {
                drawn(canvas).len() == first
            });
        }
    }

    #[gpui::test]
    async fn test_the_view_cube_turns_the_part(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let back = |part: &mut TestPart| {
            part.canvas
                .read_with(part.cx, |canvas, _| canvas.camera.unwrap().back())
        };
        part.canvas.update(part.cx, |canvas, cx| {
            canvas.camera.as_mut().unwrap().look_from([1., -1., 1.]);
            cx.notify();
        });
        part.cx.run_until_parked();
        let middle = part.cx.debug_bounds("view-cube").unwrap().center();
        // The upper side is above the corner in the middle.
        part.cx
            .simulate_click(middle - point(px(0.), px(20.)), Modifiers::default());
        assert_eq!(back(&mut part), [0., 0., 1.]);

        let (left, none) = (MouseButton::Left, Modifiers::default());
        part.cx.simulate_mouse_down(middle, left, none);
        // It goes on after the mouse has left the cube.
        let away = middle - point(px(120.), px(60.));
        part.cx.simulate_mouse_move(away, left, none);
        part.cx.simulate_mouse_up(away, left, none);
        let turned = back(&mut part);
        assert!(turned[2] < 0.95, "{turned:?}");
        part.cx.simulate_mouse_move(middle, None, none);
        assert_eq!(back(&mut part), turned);
        part.canvas
            .read_with(part.cx, |canvas, _| assert!(canvas.gesture.is_none()));
    }

    #[gpui::test]
    async fn test_sketches_on_a_plane_and_joins_components(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.run("construct.plane.offset");
        part.wait_for_form();
        part.wait_for_preview();
        part.confirm();
        part.wait_until("the plane is drawn", |canvas, _| {
            let planes = &canvas.part.as_ref().unwrap().planes;
            planes
                .iter()
                .any(|named| named.plane.origin == [0., 0., 20.])
        });
        part.look_down();
        part.click([2., 2.]);
        part.act(Sketch);
        part.wait_until("the sketch is on the plane", |canvas, _| {
            canvas
                .active_plane()
                .is_some_and(|plane| plane.origin[2] == 20.)
        });
        part.act(FinishSketch);
        part.wait_until("the sketch ends", |canvas, _| {
            canvas.active_plane().is_none()
        });

        for (name, left) in [("Frame", 0), ("Arm", 60)] {
            part.change("component.create", json!({ "name": name, "parent": 0 }));
            let corner = json!([left, 0, 0]);
            part.change(
                "solid.box",
                json!({
                    "length": 20, "width": 20, "height": 5, "corner": corner, "operation": "new",
                }),
            );
            let hole = json!({ "position": [left + 6, 6, 5], "diameter": 6, "through_all": true });
            part.change("solid.hole", hole);
        }
        part.look_down();
        part.canvas.update(part.cx, |canvas, cx| {
            canvas.camera = Some(Camera::facing(Plane::GROUND, 6.));
            cx.notify();
        });
        part.run("joint.create");
        part.wait_for_form();
        // Both places are on the rim of a hole.
        for (index, place) in [[9., 6.], [69., 6.]].into_iter().enumerate() {
            part.click(place);
            part.wait_until("the place is taken", |canvas, cx| {
                assert_eq!(canvas.form().unwrap().read(cx).refusal, None);
                canvas.form().unwrap().read(cx).picks().count() == index + 1
            });
        }
        part.wait_for_preview();
        part.confirm();
        part.wait_until("there is a joint", |canvas, _| {
            canvas.joint_values().len() == 1
        });
        let joints = part.canvas.update(part.cx, |canvas, cx| {
            let session = canvas.session(cx).unwrap();
            session.update(cx, |session, cx| session.query("joint.list", json!({}), cx))
        });
        let joints = joints.await.unwrap();
        for frame in ["frame_a", "frame_b"] {
            let origin = joints["joints"][0][frame]["origin"].as_array().unwrap();
            let origin = [0, 1, 2].map(|axis| origin[axis].as_f64().unwrap().round());
            assert_eq!(origin, [6., 6., 5.], "{frame}");
        }
    }

    fn occurrence_names(part: &mut TestPart) -> Vec<SharedString> {
        part.canvas
            .read_with(part.cx, |canvas, _| canvas.components.occurrence_names())
    }

    fn body_count(canvas: &PartCanvas) -> usize {
        canvas.part.as_ref().unwrap().bodies.len()
    }

    async fn create_box(part: &mut TestPart<'_>, name: &str, sides: [u32; 3]) -> PathBuf {
        let file = part.file.with_file_name(format!("{name}.sc"));
        let [length, width, height] = sides;
        let command = json!({ "command": "solid.box", "params": {
            "length": length, "width": width, "height": height, "corner": [0, 0, 0],
        } });
        let executor = part.cx.executor();
        engineering_engine::solidcraft::create_part(vec![command], false, &file, &executor)
            .await
            .unwrap();
        file
    }

    #[gpui::test]
    async fn test_what_is_inserted_can_be_joined(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.change(
            "solid.box",
            json!({ "length": 60, "width": 40, "height": 10, "corner": [0, 0, 0] }),
        );
        let arm = create_box(&mut part, "arm", [30, 10, 5]).await;
        part.change("component.insert_design", json!({ "path": arm }));
        part.wait_until("both are components", |canvas, _| {
            canvas.components.occurrence_names() == ["arm:1", "bracket body:1"]
                || canvas.components.occurrence_names() == ["bracket body:1", "arm:1"]
        });
        // 60 mm of bracket, 10 mm between them and 30 mm of arm.
        let extent = part
            .canvas
            .read_with(part.cx, |canvas, _| canvas.part.as_ref().unwrap().extent());
        let extent = extent.unwrap();
        assert!((extent.max[0] - extent.min[0] - 100.).abs() < 0.01);
        // The arm is 10 mm beside the bracket, and centred on it.
        part.change(
            "joint.create",
            json!({
                "type": "revolute",
                "a": { "occurrence": "arm:1", "face": [85, 20, 0] },
                "b": { "occurrence": "bracket body:1", "face": [30, 20, 10] },
            }),
        );
        part.wait_until("there is a joint", |canvas, _| {
            canvas.joint_values().len() == 1
        });
    }

    #[gpui::test]
    async fn test_a_joint_makes_a_component_of_loose_bodies(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.change(
            "solid.box",
            json!({ "length": 60, "width": 40, "height": 10, "corner": [0, 0, 0] }),
        );
        part.look_down();
        part.canvas.update_in(part.cx, |canvas, window, cx| {
            canvas.run_tool("joint.create", window, cx)
        });
        part.wait_for_form();
        part.click([30., 20.]);
        part.wait_until("the form says what is missing", |canvas, cx| {
            canvas
                .form()
                .is_some_and(|form| form.read(cx).offers_component)
        });
        part.click_on("gather-bodies");
        part.wait_until("the body is a component", |canvas, _| {
            canvas.components.occurrence_names() == ["bracket body:1"]
        });
        part.wait_for_form();
        part.click([30., 20.]);
        part.wait_until("the form takes the part", |canvas, cx| {
            let form = canvas.form().map(|form| form.read(cx));
            form.is_some_and(|form| form.refusal.is_none() && form.picks().next().is_some())
        });
    }

    #[gpui::test]
    async fn test_loose_bodies_stay_free_beside_a_fixed_part(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        // The engine fixes the first component of an empty design.
        let arm = create_box(&mut part, "arm", [30, 10, 5]).await;
        part.change("component.insert_design", json!({ "path": arm }));
        part.change(
            "solid.box",
            json!({ "length": 60, "width": 40, "height": 10, "corner": [50, 0, 0] }),
        );
        part.change(engineering_engine::solidcraft::GATHER_BODIES, json!({}));
        part.wait_until("the body is a component", |canvas, _| {
            canvas.components.occurrence_names().len() == 2
        });
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(canvas.components.fixed_names(), ["arm:1"]);
        });
    }

    #[gpui::test]
    async fn test_plays_a_motion_without_changing_the_design(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        for (name, sides) in [("plate", [60, 40, 5]), ("lever", [20, 10, 5])] {
            let file = create_box(&mut part, name, sides).await;
            part.change("component.insert_design", json!({ "path": file }));
        }
        // The lever lies on the plate and turns around their middles.
        part.change(
            "joint.create",
            json!({
                "type": "revolute",
                "a": { "occurrence": "lever:1", "face": [10, 5, 0] },
                "b": { "occurrence": "plate:1", "face": [30, 20, 5] },
            }),
        );
        part.wait_until("there is a joint", |canvas, _| {
            canvas.joint_values().len() == 1
        });
        let sides = |canvas: &PartCanvas| {
            let part = canvas.part.as_ref().unwrap();
            let placements = canvas.motion_of(part);
            let is_lever = |body: &crate::part::Body| body.within.iter().any(|it| it == "lever:1");
            let index = part.bodies.iter().position(is_lever).unwrap();
            let corners = part.indices[part.bodies[index].indices.clone()].iter();
            let corners = corners.map(|corner| {
                let at = part.vertices[*corner as usize].position;
                placements.get(index).map_or(at, |it| it.point(at))
            });
            let extent = Extent::around(corners).unwrap();
            (
                extent.size().map(f32::round),
                extent.middle().map(f32::round),
            )
        };
        let still = part.canvas.read_with(part.cx, |canvas, _| sides(canvas));
        assert_eq!(still.1, [30., 20., 8.]);

        part.click_on("new-study");
        part.wait_until("the study is shown", |canvas, _| {
            canvas.motion.names() == ["Motion 1"] && canvas.motion.is_shown()
        });
        // At the end of the four seconds, it has turned by a quarter.
        part.click_on_time(0.99);
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(canvas.motion.step(), Some(80.))
        });
        part.click_on("motion-value-1");
        part.cx.simulate_input("90");
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("the motion is known", |canvas, _| canvas.motion.has_poses());
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(canvas.motion.points(), [(0, 0.), (80, 90.)]);
            let (size, middle) = sides(canvas);
            assert_eq!(size, [10., 20., 5.]);
            assert_eq!(middle, still.1);
        });

        part.click_on("check-motion");
        part.wait_until("the motion is checked", |canvas, _| {
            canvas.motion.collisions() == Some(0)
        });

        // Playing goes on from the start, because it was at the end.
        part.click_on("play-motion");
        assert!(
            part.canvas
                .read_with(part.cx, |canvas, _| canvas.motion.is_playing())
        );
        for _ in 0..130 {
            part.cx.executor().advance_clock(Duration::from_millis(16));
        }
        part.canvas.read_with(part.cx, |canvas, _| {
            let step = canvas.motion.step().unwrap();
            assert!((35. ..45.).contains(&step), "{step}");
        });
        for _ in 0..140 {
            part.cx.executor().advance_clock(Duration::from_millis(16));
        }
        part.canvas.read_with(part.cx, |canvas, _| {
            assert!(!canvas.motion.is_playing());
            assert_eq!(canvas.motion.step(), Some(80.));
        });

        // Escape puts the parts back, and the design is what it was.
        part.act(menu::Cancel);
        part.canvas.read_with(part.cx, |canvas, _| {
            assert!(!canvas.motion.is_shown());
            assert_eq!(sides(canvas), still);
            assert_eq!(canvas.joint_values(), [0.]);
        });
    }

    #[gpui::test]
    async fn test_shows_collisions_and_stops_at_them(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let parts = [
            ("plate", [60, 60, 5]),
            ("lever", [40, 6, 5]),
            ("post", [4, 4, 20]),
        ];
        for (name, sides) in parts {
            let file = create_box(&mut part, name, sides).await;
            part.change("component.insert_design", json!({ "path": file }));
        }
        // The lever turns around the middle of the plate, and the post stands
        // in its way.
        part.change(
            "occurrence.move",
            json!({ "occurrence": "post:1", "translate": [-92, 14, 5] }),
        );
        part.change(
            "joint.create",
            json!({
                "type": "revolute",
                "a": { "occurrence": "lever:1", "face": [90, 30, 0] },
                "b": { "occurrence": "plate:1", "face": [30, 30, 5] },
            }),
        );
        part.wait_until("there is a joint", |canvas, _| {
            canvas.joint_values().len() == 1
        });
        part.click_on("new-study");
        part.wait_until("the study is shown", |canvas, _| {
            canvas.motion.names() == ["Motion 1"] && canvas.motion.is_shown()
        });
        part.click_on_time(0.99);
        part.click_on("motion-value-1");
        part.cx.simulate_input("90");
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("the motion is known", |canvas, _| canvas.motion.has_poses());
        assert!(!part.shows("collision-times"));

        let names = |canvas: &PartCanvas| -> Vec<String> {
            let shown = canvas.part.as_ref().unwrap();
            let bodies = canvas.colliding_bodies(shown).into_iter();
            let mut names: Vec<_> = bodies.map(|it| shown.bodies[it].within.join("/")).collect();
            names.sort();
            names
        };
        let text = |canvas: &PartCanvas| canvas.collision_now().map(|it| it.text.clone());
        part.click_on("check-motion");
        part.wait_until("the collision is found", |canvas, _| {
            canvas.motion.collisions() == Some(1)
        });
        part.cx.run_until_parked();
        assert!(part.shows("collision-times"));
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(names(canvas), ["lever:1", "post:1"]);
            assert!(text(canvas).unwrap().contains("runs into"));
            let shown = canvas.part.as_ref().unwrap();
            let outline = canvas.collision_outline(shown, &canvas.motion_of(shown));
            let ends = outline.iter().flat_map(|line| [line.start, line.end]);
            let extent = Extent::around(ends).expect("an outline");
            // The post, up to the height of the lever.
            assert_eq!(extent.min.map(f32::round), [28., 42., 5.]);
            assert_eq!(extent.max.map(f32::round), [32., 46., 10.]);
        });
        part.click_on_time(0.01);
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(names(canvas), Vec::<String>::new());
            assert_eq!(text(canvas), None);
        });

        part.click_on_time(0.99);
        part.click_on("stop-at-contact");
        part.wait_until("the lever stops at the post", |canvas, _| {
            text(canvas).is_some_and(|text| text.contains("stops there"))
        });
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(names(canvas), ["lever:1", "post:1"]);
            let shown = canvas.part.as_ref().unwrap();
            let turned = canvas.motion_of(shown);
            // At 90 degrees, its long side would lie along the Y axis.
            let least = turned.iter().map(|placement| placement.columns[0][0]);
            let least = least.fold(1., f32::min);
            assert!((0.1..0.9).contains(&least), "{least}");
        });
        part.click_on("stop-at-contact");
        part.wait_until("the lever goes on again", |canvas, _| {
            text(canvas).is_none()
        });
    }

    #[gpui::test]
    async fn test_aligns_components_and_marks_joint_origins(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        for (name, sides) in [("plate", [60, 40, 5]), ("lever", [20, 10, 5])] {
            let file = create_box(&mut part, name, sides).await;
            part.change("component.insert_design", json!({ "path": file }));
        }
        part.change(
            "occurrence.move",
            json!({ "occurrence": "lever:1", "translate": [-110, -15, 0] }),
        );
        part.wait_until("the components are known", |canvas, _| {
            canvas.components.occurrence_names().len() == 2
        });
        part.look_down();
        part.run("occurrence.align");
        part.wait_for_form();
        part.click([-30., 5.]);
        part.wait_until("the lever is picked", |canvas, cx| {
            canvas.form().unwrap().read(cx).picks().count() == 1
        });
        part.click([30., 20.]);
        part.wait_for_preview();
        part.confirm();
        let top = |canvas: &PartCanvas| canvas.part.as_ref().unwrap().extent().unwrap().max[2];
        part.wait_until("the faces touch", |canvas, _| top(canvas) == 10.);

        part.look_down();
        part.run("joint.origin");
        part.wait_for_form();
        part.click([5., 5.]);
        part.wait_until("the place is picked", |canvas, cx| {
            canvas.form().unwrap().read(cx).picks().count() == 1
        });
        part.confirm();
        part.wait_until("the origin can be used by joints", |canvas, _| {
            canvas.joints.origins() == ["Joint Origin1"]
        });
    }

    #[gpui::test]
    async fn test_gives_a_part_a_material_that_a_person_defined(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.change(
            "solid.box",
            json!({ "length": 40, "width": 30, "height": 10, "corner": [0, 0, 0] }),
        );
        part.cx.update(|_, cx| {
            editor::init(cx);
            engineering_workbench::init(cx);
        });
        let materials = part.cx.update(|_, cx| Materials::global(cx));
        let windows = part
            .cx
            .window_handle()
            .downcast::<MultiWorkspace>()
            .unwrap();
        let windows = windows.root(part.cx).unwrap();
        let workspace = windows.read_with(part.cx, |windows, _| windows.workspace().clone());
        let library = workspace.update_in(part.cx, |workspace, window, cx| {
            open_material_library(workspace, window, cx)
        });
        part.cx.run_until_parked();

        // A new material asks for its name, and then for what is clicked.
        part.click_button("new-material");
        part.cx.simulate_input("Printed PETG");
        part.cx.dispatch_action(menu::Confirm);
        for (field, value) in [("material-field-2", "1270"), ("material-field-7", "0.2")] {
            part.click_button(field);
            part.cx.simulate_input(value);
            part.cx.dispatch_action(menu::Confirm);
        }
        part.cx.run_until_parked();
        materials.read_with(part.cx, |materials, _| {
            let own = materials.library().find("Printed PETG").unwrap();
            assert_eq!(own.summary(), "1270 kg/m³ · 0.2 W/(m·K)");
        });
        // A value that cannot be stays open until it is corrected.
        part.click_button("material-field-4");
        part.cx.simulate_input("3");
        part.cx.dispatch_action(menu::Confirm);
        part.cx.dispatch_action(menu::Cancel);
        let ratio = materials.read_with(part.cx, |materials, _| {
            let own = materials.library().find("Printed PETG").unwrap();
            own.value(Property::PoissonRatio)
        });
        assert_eq!(ratio, None);

        let view = part.view.clone();
        workspace.update_in(part.cx, |workspace, window, cx| {
            workspace.activate_item(&view, true, true, window, cx);
        });
        drop(library);
        part.look_down();
        part.run("material.assign");
        part.wait_for_form();
        part.click([5., 5.]);
        // With the shortcuts of the app, letters must still reach the search.
        part.cx.update(|_, cx| {
            let shortcuts = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            );
            cx.bind_keys(shortcuts.unwrap());
        });
        part.click_button("choose-material");
        // The list takes the keyboard two frames after it opens, and a test
        // window draws no frames by itself.
        for _ in 0..2 {
            part.cx.update(|window, cx| window.simulate_next_frame(cx));
            part.cx.run_until_parked();
        }
        part.cx.simulate_input("petg");
        part.cx.run_until_parked();
        part.cx.dispatch_action(menu::Confirm);
        part.cx.run_until_parked();
        part.canvas.read_with(part.cx, |canvas, cx| {
            let form = canvas.form().unwrap().read(cx);
            assert_eq!(form.chosen("material"), Some("Printed PETG"));
        });
        part.confirm();
        part.wait_until("the material is set", |canvas, _| canvas.form().is_none());
        let session = part
            .canvas
            .read_with(part.cx, |canvas, cx| canvas.session(cx));
        let kept = session.unwrap().update(part.cx, |session, cx| {
            let named = json!({ "material": "Printed PETG" });
            session.query("material.inspect", named, cx)
        });
        let kept = kept.await.unwrap();
        assert_eq!(kept["density_g_cm3"], 1.27);
        assert!(
            kept["physical_card"]
                .to_string()
                .contains("thermal_conductivity")
        );
    }

    #[gpui::test]
    async fn test_lists_materials_and_standard_parts(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.change(
            "solid.box",
            json!({ "length": 40, "width": 30, "height": 10, "corner": [0, 0, 0] }),
        );
        part.change(
            "solid.hole",
            json!({ "position": [20, 15, 10], "diameter": 6.6, "depth": 10 }),
        );
        part.look_down();

        part.run("material.assign");
        part.wait_for_form();
        part.click([5., 5.]);
        part.choose("material", "Aluminum 6061-T6");
        part.confirm();
        part.wait_until("the material is set", |canvas, _| canvas.form().is_none());

        // The size comes from the hole that is clicked.
        part.run("parts.fastener");
        part.wait_for_form();
        part.choose("family", "hex_bolt");
        part.click([23.3, 15.]);
        part.confirm();
        part.wait_until("the bolt is there", |canvas, _| {
            canvas.form().is_none() && canvas.part.as_ref().unwrap().bodies.len() == 2
        });

        part.run(layout::BILL);
        part.wait_until("the parts are listed", |canvas, _| canvas.bill().is_some());
        part.canvas.read_with(part.cx, |canvas, _| {
            let bill = canvas.bill().unwrap();
            let [bolt] = &bill.lines[..] else {
                panic!("{bill:?}");
            };
            assert!(bolt.name.starts_with("Hex Bolt M6"), "{bolt:?}");
            assert!(bolt.details[0].starts_with("ISO 4017 M6"), "{bolt:?}");
            assert!(bill.notes[0].contains("Not listed"), "{bill:?}");
        });
        part.click_button("list-loose-bodies");
        part.wait_until("the plate is listed too", |canvas, _| {
            canvas
                .bill()
                .is_some_and(|bill| bill.lines.len() == 2 && bill.notes.is_empty())
        });
        part.canvas.read_with(part.cx, |canvas, _| {
            let bill = canvas.bill().unwrap();
            assert!(bill.notes.is_empty(), "{bill:?}");
            let plate = bill
                .lines
                .iter()
                .find(|line| line.values[4] == "Aluminum 6061-T6")
                .unwrap();
            let expected = (40. * 30. - std::f64::consts::PI * 3.3 * 3.3) * 10. * 2.7e-3;
            let mass: f64 = plate.values[7].parse().unwrap();
            assert!((mass - expected).abs() < 0.01, "{mass} is not {expected}");
        });
        part.click_button("export-bill");
        let file = part.canvas.read_with(part.cx, |canvas, cx| {
            let design = canvas.design.read(cx).abs_path().clone();
            let name = design.file_stem().unwrap().to_string_lossy().into_owned();
            design.with_file_name(format!("bom/{name}-mechanical-bom.csv"))
        });
        let list = std::fs::read_to_string(file).unwrap();
        assert!(list.contains(",Aluminum 6061-T6,"), "{list}");
        assert!(list.contains(",ISO 4017 M6"), "{list}");
    }

    #[gpui::test]
    async fn test_tools_find_the_face_that_was_clicked(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.change("sketch.create", json!({ "plane": "XZ" }));
        part.change("sketch.line", json!({ "points": [[0, 0], [0, 40]] }));
        part.change("sketch.finish", json!({}));
        part.run("frame.member");
        part.wait_for_form();
        part.choose("sketch", "Sketch1");
        part.confirm();
        part.wait_until("the member is there", |canvas, _| {
            canvas.form().is_none() && canvas.part.as_ref().unwrap().bodies.len() == 1
        });
        // The tube stands upright, so its upper end is a thin square ring.
        part.look_down();
        part.run("frame.end_cap");
        part.wait_for_form();
        part.click([18.5, 0.]);
        part.confirm();
        part.wait_until("the tube is closed", |canvas, _| {
            canvas.part.as_ref().unwrap().bodies.len() == 2
        });
    }

    /// Draws lines in a sketch of their own.
    fn sketch_lines(part: &mut TestPart, plane: &'static str, lines: &[&[[i32; 2]]]) {
        part.change("sketch.create", json!({ "plane": plane }));
        for points in lines {
            part.change("sketch.line", json!({ "points": points }));
        }
        part.change("sketch.finish", json!({}));
    }

    fn add_box(part: &mut TestPart, corner: Vector, [length, width, height]: Vector) {
        let sizes = json!({
            "corner": corner, "length": length, "width": width, "height": height,
        });
        part.change("solid.box", sizes);
    }

    #[gpui::test]
    async fn test_bends_sheets_along_lines_and_paths(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let outline: &[[i32; 2]] = &[[0, 0], [60, 0], [60, 40], [0, 40], [0, 0]];
        sketch_lines(&mut part, "XY", &[outline]);
        part.change("sheet.flange", json!({ "sketch": "Sketch1" }));
        sketch_lines(&mut part, "XZ", &[&[[60, 2], [60, 17], [75, 17]]]);
        let flat = part.face_count();
        part.look_from([1., -1., -0.6]);
        let picks = [[60., 20., 0.], [60., 0., -10.], [68., 0., -17.]];
        part.use_tool("sheet.path_flange", &picks);
        let flanged = part.face_count();
        assert!(flanged > flat, "{flanged} of {flat}");

        sketch_lines(&mut part, "XY", &[&[[20, -5], [20, 45]]]);
        part.look_down();
        part.use_tool("sheet.jog", &[[20., -3., 0.]]);
        assert!(part.face_count() > flanged);
        assert_eq!(part.body_count(), 1);
    }

    #[gpui::test]
    async fn test_builds_a_frame(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        add_box(&mut part, [0., 0., 0.], [60., 60., 5.]);
        add_box(&mut part, [0., 0., 5.], [5., 60., 60.]);
        part.look_from([1., -0.6, 0.8]);
        part.use_tool("frame.gusset", &[[40., 30., 5.], [5., 30., 45.]]);
        assert_eq!(part.body_count(), 3);
    }

    #[gpui::test]
    async fn test_changes_the_members_of_a_frame(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        // A post, and a beam that starts inside it. Up is the other way in
        // the sketch.
        sketch_lines(&mut part, "XZ", &[&[[0, 40], [0, -60]]]);
        sketch_lines(&mut part, "XZ", &[&[[5, 0], [100, 0]]]);
        for sketch in ["Sketch1", "Sketch2"] {
            let profile = json!({ "size": "SHS 40x40x3.2" });
            let member = json!({ "sketch": sketch, "profile": profile });
            part.change("frame.member", member);
        }
        let reach = |part: &mut TestPart, axis: usize| {
            let part = part.canvas.read_with(part.cx, |canvas, _| {
                let part = canvas.part.clone().unwrap();
                let faces = part.faces.iter().filter(|face| face.body == 1);
                let corners = faces.flat_map(|face| part.indices[face.indices.clone()].to_vec());
                let corners = corners.map(|corner| part.vertices[corner as usize].position[axis]);
                corners.collect::<Vec<_>>()
            });
            let least = part.iter().copied().fold(f32::INFINITY, f32::min);
            (
                least,
                part.iter().copied().fold(f32::NEG_INFINITY, f32::max),
            )
        };
        assert!((reach(&mut part, 0).0 - 5.).abs() < 0.1);
        part.look_from([1., -1., 0.5]);
        part.use_tool("frame.trim", &[[0., -20., 40.], [60., -20., 0.]]);
        assert!((reach(&mut part, 0).0 - 20.).abs() < 0.1);

        // The end is a thin square ring.
        part.use_tool("frame.end_plate", &[[100., 0., 18.5]]);
        assert_eq!(part.body_count(), 3);
        part.act(Undo);
        part.wait_until("the plate is gone", |canvas, _| {
            canvas.part.as_ref().unwrap().bodies.len() == 2
        });
        part.use_tool("frame.rotate_member", &[[60., -20., 0.]]);
        let (least, most) = reach(&mut part, 2);
        assert!(most - least > 50., "{least} to {most}");
    }

    #[gpui::test]
    async fn test_places_planes_axes_and_points(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        add_box(&mut part, [-30., -20., 0.], [60., 40., 20.]);
        part.look_from([1., -1., 1.]);
        let top = [0., 0., 20.];
        let (front, side) = ([0., -20., 20.], [30., 0., 20.]);
        let (near, left, right) = ([30., -20., 20.], [-30., -20., 20.], [30., 20., 20.]);
        let tools: [(&'static str, &[Vector]); 7] = [
            ("construct.plane", &[near, left, right]),
            ("construct.axis", &[left, right]),
            ("construct.point", &[near]),
            ("construct.plane.perpendicular", &[top, front]),
            ("construct.plane.square_to_line", &[front, right]),
            ("construct.point.along_path", &[side]),
            ("construct.point.average", &[left, right]),
        ];
        for (command, picks) in tools {
            let before = part
                .canvas
                .read_with(part.cx, |canvas, _| canvas.scene_version);
            part.use_tool(command, picks);
            part.wait_until(command, |canvas, _| canvas.scene_version > before);
        }
        let design = part.canvas.update(part.cx, |canvas, cx| {
            let session = canvas.session(cx).unwrap();
            let arguments = json!({ "measure": false });
            session.update(cx, |session, cx| {
                session.query_as::<Value>("inspect_design", arguments, cx)
            })
        });
        let design = design.await.unwrap().to_string();
        for name in [
            "Plane1", "Plane2", "Plane3", "Axis1", "Point1", "Point2", "Point3",
        ] {
            assert!(design.contains(name), "{name} is not there");
        }
    }

    #[gpui::test]
    async fn test_makes_and_matches_surfaces(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        sketch_lines(
            &mut part,
            "XY",
            &[&[[0, 0], [40, 0], [40, 30], [0, 30], [0, 0]]],
        );
        part.look_down();
        let around = [[20., 0., 0.], [40., 15., 0.], [20., 30., 0.], [0., 15., 0.]];
        part.use_tool("surface.boundary", &around);
        assert_eq!(part.body_count(), 1);

        sketch_lines(&mut part, "XZ", &[&[[42, -2], [80, -10]]]);
        let sheet = json!({ "sketch": "Sketch2", "curves": ["l1"], "distance": "30" });
        part.change("surface.extrude", sheet);
        assert_eq!(part.body_count(), 2);
        let extent = |part: &mut TestPart| {
            part.canvas.read_with(part.cx, |canvas, _| {
                let part = canvas.part.as_ref().unwrap();
                let faces = part.faces.iter().filter(|face| face.body == 1);
                let corners = faces.flat_map(|face| part.indices[face.indices.clone()].to_vec());
                let corners = corners.map(|corner| part.vertices[corner as usize].position[0]);
                corners.fold(f32::INFINITY, f32::min)
            })
        };
        assert!((extent(&mut part) - 42.).abs() < 0.1);
        part.look_down();
        let middle = part.canvas.read_with(part.cx, |canvas, _| {
            let part = canvas.part.as_ref().unwrap();
            let faces = part.faces.iter().filter(|face| face.body == 1);
            let corners = faces.flat_map(|face| part.indices[face.indices.clone()].to_vec());
            let sides: Vec<_> = corners
                .map(|corner| part.vertices[corner as usize].position[1])
                .collect();
            sides.iter().sum::<f32>() / sides.len() as f32
        });
        assert!(
            (middle - 15.).abs() < 1.,
            "it lies beside the other at {middle}"
        );
        part.use_tool(
            "surface.match",
            &[[60., 15., 0.], [20., 15., 0.], [40., 15., 0.]],
        );
        assert!((extent(&mut part) - 40.).abs() < 0.1);
    }

    #[gpui::test]
    async fn test_draws_curves_from_the_part(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        add_box(&mut part, [-30., -20., 0.], [60., 40., 20.]);
        sketch_lines(&mut part, "XY", &[&[[-20, -10], [20, -5]]]);
        part.change("sketch.create", json!({ "plane": "XY" }));
        part.change("sketch.line", json!({ "points": [[50, 0], [80, 1]] }));
        part.look_from([1., -1., 1.]);
        let shown = |part: &mut TestPart| {
            let sketch = part.canvas.read_with(part.cx, |canvas, cx| {
                let session = canvas.session(cx).unwrap();
                (session, json!({}))
            });
            let (session, arguments) = sketch;
            session.update(part.cx, |session, cx| {
                session.query_as::<Value>("sketch.inspect", arguments, cx)
            })
        };
        let count = |sketch: &Value| {
            ["curves", "wires"]
                .map(|kind| sketch[kind].as_array().unwrap().len())
                .iter()
                .sum::<usize>()
        };
        let mut before = count(&shown(&mut part).await.unwrap());
        assert_eq!(before, 1);
        let (top, front) = ([-20., 10., 20.], [0., -20., 10.]);
        // The line of the other sketch lies under the part.
        let line = [0., -7.5, 0.];
        let tools: [(&'static str, &[Vector]); 5] = [
            ("sketch.isoparametric_curve", &[top]),
            ("sketch.project_to_surface", &[top, line]),
            ("sketch.intersection_curve", &[front, top]),
            ("sketch.spun_profile", &[top]),
            ("sketch.fit_curves_to_section", &[top]),
        ];
        for (command, picks) in tools {
            part.run(command);
            part.wait_for_form();
            for place in picks {
                part.click_place(*place);
            }
            if command == "sketch.spun_profile" {
                part.choose("axis", "X");
            }
            part.wait_for_preview();
            part.confirm();
            let after = count(&shown(&mut part).await.unwrap());
            assert!(after > before, "{command} added nothing");
            before = after;
        }

        // The line is nearly level, and becomes so.
        part.use_tool("sketch.constrainer", &[[65., 0.5, 0.]]);
        let sketch = shown(&mut part).await.unwrap();
        assert!(sketch["constraints"].to_string().contains("horizontal"));
        part.run("sketch.inspect");
        part.wait_until("the sketch is checked", |canvas, _| {
            canvas.report_text().contains("Can Still Move")
        });
        part.run("sketch.cancel");
        part.wait_until("the sketch is closed", |canvas, _| {
            canvas.active_sketch().is_none()
        });
    }

    #[gpui::test]
    async fn test_constrains_components_and_checks_edges(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        add_box(&mut part, [-30., -20., 0.], [60., 40., 20.]);
        part.change(
            "solid.hole",
            json!({ "position": [0, 0, 20], "diameter": "8", "depth": "20" }),
        );
        part.look_down();
        for (command, picks, answer) in [
            ("inspect.socket_reach", &[[4., 0., 20.]][..], "Fits"),
            ("inspect.continuity", &[][..], "Sharp"),
        ] {
            part.run(command);
            part.wait_for_form();
            for place in picks {
                part.click_place(*place);
            }
            part.cx.dispatch_action(menu::Confirm);
            part.wait_until(answer, |canvas, _| canvas.report_text().contains(answer));
        }

        add_box(&mut part, [50., -20., 40.], [30., 40., 10.]);
        for body in ["Body1", "Body2"] {
            part.change("component.from_bodies", json!({ "bodies": [body] }));
        }
        part.look_from([1., -1., 1.]);
        part.run("assembly.constraint.create");
        part.wait_for_form();
        part.choose("type", "flush");
        for place in [[-20., -10., 20.], [60., 0., 50.]] {
            part.click_place(place);
        }
        part.wait_for_preview();
        part.confirm();
        part.canvas.update(part.cx, |canvas, cx| {
            canvas.shade(Shading::Draft, cx);
            assert!(canvas.hint(cx).unwrap().contains("mold"));
            // The same choice again brings the real colours back.
            canvas.shade(Shading::Draft, cx);
            assert_eq!(canvas.shading, Shading::Plain);
        });
        part.wait_until("both tops are level", |canvas, _| {
            let extent = canvas.part.as_ref().unwrap().solid_extent().unwrap();
            (extent.max[2] - 20.).abs() < 0.1
        });
    }

    #[gpui::test]
    async fn test_drawings_say_how_exact_a_part_must_be(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        add_box(&mut part, [-30., -20., 0.], [60., 40., 12.]);
        part.canvas
            .update(part.cx, |canvas, cx| canvas.create_drawing(cx));
        wait_for_objects(&mut part, "view", 4);
        let top = part.canvas.read_with(part.cx, |canvas, _| {
            let views = canvas.sheet_objects("view").into_iter();
            let is_top = |[width, height]: [f32; 2]| (width / height - 1.5).abs() < 0.01;
            views
                .map(|(_, extent)| extent)
                .find(|extent| is_top(extent.size()))
                .unwrap()
        });
        let [x, y] = top.middle();
        use crate::sheet_view::Characteristic::{Flatness, Perpendicularity};
        let place = |part: &mut TestPart, tool, edge, at| {
            part.act(crate::UseSheetTool { tool });
            click_sheet(part, edge);
            part.wait_until("the edge is found", |canvas, _| canvas.picked_lines() == 1);
            click_sheet(part, at);
        };
        let (left, below) = ([top.min[0], y], [x, top.max[1]]);

        // Without a datum, a tolerance that needs one is not placed.
        let square = crate::SheetTool::Tolerance(Perpendicularity);
        let beside = [x + 5., top.max[1] + 14.];
        place(&mut part, square, below, beside);
        part.wait_until("it asks for a datum", |canvas, cx| {
            let notice = canvas.design.read(cx).notice_text();
            notice.is_some_and(|notice| notice.contains("needs a datum"))
        });
        part.act(menu::Cancel);
        let aside = [top.min[0] - 14., y];
        place(&mut part, crate::SheetTool::Datum, left, aside);
        wait_for_objects(&mut part, "datum_feature", 1);
        part.act(menu::Cancel);
        place(&mut part, square, below, beside);
        wait_for_objects(&mut part, "feature_frame", 1);
        part.act(menu::Cancel);
        let flat = crate::SheetTool::Tolerance(Flatness);
        place(&mut part, flat, [x, top.min[1]], [x, top.min[1] - 12.]);
        wait_for_objects(&mut part, "feature_frame", 2);
        part.act(menu::Cancel);

        let frame = part.canvas.read_with(part.cx, |canvas, _| {
            let frames = canvas.sheet_objects("feature_frame").into_iter();
            let mut extents = frames.map(|(_, extent)| extent);
            extents.find(|extent| extent.max[1] > y).unwrap()
        });
        click_sheet(&mut part, [frame.max[0] - 3., frame.max[1] - 3.]);
        part.wait_until("the tolerance is read", |canvas, _| {
            canvas
                .sheet_details()
                .is_some_and(|details| details["text"] == "⟂ | 0.1 | A")
        });
        part.click_on("sheet-field-Tolerance");
        part.cx.simulate_keystrokes("cmd-a");
        part.cx.simulate_input("0.05");
        part.cx.dispatch_action(menu::Confirm);
        part.wait_until("the tolerance is tighter", |canvas, _| {
            canvas
                .sheet_details()
                .is_some_and(|details| details["text"] == "⟂ | 0.05 | A")
        });

        let right = [top.max[0], y];
        place(
            &mut part,
            crate::SheetTool::Leader,
            right,
            [top.max[0] + 10., y],
        );
        part.cx.simulate_input("Polish");
        part.cx.dispatch_action(menu::Confirm);
        wait_for_objects(&mut part, "note", 1);
    }

    #[gpui::test]
    async fn test_finds_what_a_printer_cannot_make(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        // A thin plate that sticks out from the top of a block.
        let boxes = [([20, 20, 20], [0., 0., 0.]), ([40, 20, 1], [20., 0., 15.])];
        for ([length, width, height], corner) in boxes {
            part.change(
                "solid.box",
                json!({
                    "length": length, "width": width, "height": height, "corner": corner,
                    "operation": "join",
                }),
            );
        }
        let marks = |canvas: &PartCanvas| {
            let camera = canvas.camera.unwrap();
            canvas.report_marks(&camera).len() / 2
        };
        part.run("inspect.overhang.report");
        part.wait_for_form();
        part.confirm();
        part.wait_until("the overhang is marked", |canvas, _| marks(canvas) > 0);
        part.canvas.read_with(part.cx, |canvas, _| {
            assert!(
                canvas.report_text().contains("800 mm²"),
                "{}",
                canvas.report_text()
            );
            let shown = canvas.part.as_ref().unwrap();
            let [face] = canvas.report_faces(shown)[..] else {
                panic!("one face leans out");
            };
            for corner in &shown.indices[shown.faces[face].indices.clone()] {
                assert_eq!(shown.vertices[*corner as usize].position[2], 15.);
            }
            let verdict = canvas.report_verdict().unwrap();
            assert_eq!(
                verdict.text,
                "1 face leans out more than 45° and needs support."
            );
            assert_eq!(canvas.report_labels()[0].0, "90°");
        });

        part.run("inspect.thickness");
        part.wait_for_form();
        part.canvas.update_in(part.cx, |canvas, window, cx| {
            let form = canvas.form().unwrap().clone();
            form.update(cx, |form, cx| form.edit_named("min", window, cx));
        });
        part.cx.run_until_parked();
        part.cx.simulate_input("2");
        part.confirm();
        part.wait_until("the thin plate is found", |canvas, _| {
            canvas.report_text().contains("1 mm") && marks(canvas) > 0
        });
        let verdict = "Walls are thinner than 2 mm. The thinnest is 1 mm.";
        part.canvas.update(part.cx, |canvas, cx| {
            // The engine counts the check as a change and sends the part again.
            canvas.refresh_tools(cx);
            assert_eq!(canvas.report_verdict().unwrap().text, verdict);
            let shown = canvas.part.as_ref().unwrap();
            let mut heights: Vec<_> = canvas
                .report_faces(shown)
                .into_iter()
                .map(|face| {
                    let corners = shown.indices[shown.faces[face].indices.clone()].iter();
                    let heights = corners.map(|it| shown.vertices[*it as usize].position[2]);
                    let heights: Vec<_> = heights.collect();
                    assert!(heights.iter().all(|height| *height == heights[0]));
                    heights[0]
                })
                .collect();
            heights.sort_by(f32::total_cmp);
            assert_eq!(heights, [15., 16.]);
        });
        part.change("solid.box", json!({ "length": 5, "width": 5, "height": 5 }));
        part.wait_until("the check is out of date", |canvas, _| {
            canvas.report_verdict().is_none()
        });
    }

    /// Drags with the mouse, as a person does.
    fn drag(part: &mut TestPart, from: Point<Pixels>, to: Point<Pixels>) {
        let (left, none) = (MouseButton::Left, Modifiers::default());
        part.cx.simulate_mouse_down(from, left, none);
        for share in [0.1, 0.5, 0.9, 1.] {
            let on_the_way = from + (to - from) * share;
            part.cx.simulate_mouse_move(on_the_way, left, none);
            part.cx.run_until_parked();
        }
        part.cx.simulate_mouse_up(to, left, none);
        part.cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_files_dragged_from_the_project_panel(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.cx.update(|_, cx| crate::init(cx));
        for name in ["plate", "post"] {
            let file = create_box(&mut part, name, [60, 40, 5]).await;
            part.wait_for_file(&file);
        }
        let workspace = part
            .cx
            .update(|window, cx| Workspace::for_window(window, cx));
        let workspace = workspace.unwrap();
        let panel_context = part.cx.update(|window, cx| window.to_async(cx));
        let panel = ProjectPanel::load(workspace.downgrade(), panel_context).await;
        workspace.update_in(part.cx, |workspace, window, cx| {
            workspace.add_panel(panel.unwrap(), window, cx);
            workspace.open_panel::<ProjectPanel>(window, cx);
        });
        part.cx.run_until_parked();
        let row = |part: &mut TestPart, selector: &'static str| {
            part.cx.debug_bounds(selector).unwrap().center()
        };
        let plate = row(&mut part, "project-panel-entry-plate.sc");
        let post = row(&mut part, "project-panel-entry-post.sc");

        drag(&mut part, plate, post);
        let (question, _) = part.cx.pending_prompt().expect("a file dropped on a file");
        assert_eq!(question, "Start an assembly with post.sc and plate.sc?");
        part.cx.simulate_prompt_answer("Cancel");
        part.cx.run_until_parked();

        let middle = part.canvas.read_with(part.cx, |it, _| it.bounds.center());
        drag(&mut part, plate, middle);
        let (question, _) = part
            .cx
            .pending_prompt()
            .expect("a file dropped on the part");
        assert_eq!(question, "Put bracket.sc and plate.sc together?");
        part.cx.simulate_prompt_answer("Cancel");
    }

    #[gpui::test]
    async fn test_step_files_and_dropped_files(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.cx.update(|_, cx| crate::init(cx));
        let plate = create_box(&mut part, "plate", [60, 40, 5]).await;
        part.change(
            "solid.box",
            json!({ "length": 20, "width": 10, "height": 5 }),
        );
        let step = part.file.with_file_name("shape.step");
        let session = part
            .canvas
            .read_with(part.cx, |canvas, cx| canvas.session(cx).unwrap());
        let exported = session.update(part.cx, |session, cx| {
            session.query("file.export", json!({ "path": step }), cx)
        });
        exported.await.unwrap();

        // The open part has changes, which an assembly would not have.
        let offer = |part: &mut TestPart, file: &std::path::Path| {
            let is_taken = part.canvas.update_in(part.cx, |canvas, window, cx| {
                canvas.offer_file(file.to_owned(), window, cx)
            });
            assert!(is_taken);
        };
        offer(&mut part, &plate);
        part.cx.simulate_prompt_answer("New Assembly");
        part.wait_until("it asks to save first", |canvas, cx| {
            let notice = canvas.design.read(cx).notice_text();
            notice.is_some_and(|notice| notice.starts_with("Save bracket.sc first"))
        });
        let project = part.project.clone();
        let save = part.view.update_in(part.cx, |view, window, cx| {
            view.save(SaveOptions::default(), project, window, cx)
        });
        save.await.unwrap();
        offer(&mut part, &plate);
        part.cx.simulate_prompt_answer("New Assembly");
        let assembly = part.file.with_file_name("bracket-assembly.sc");
        part.wait_until("the assembly is there", |_, _| assembly.exists());

        // The same from the project panel, with a file that is not open.
        let project = part.project.clone();
        let paths = [&step, &plate].map(|file| part.wait_for_file(file));
        let [dropped, target] = &paths;
        let is_offered = part.cx.update(|window, cx| {
            // Text has no place in an assembly.
            let notes = ProjectPath {
                worktree_id: target.worktree_id,
                path: util::rel_path::rel_path("notes.txt").into(),
            };
            assert!(!workspace::combine_files(
                &project, &notes, target, window, cx
            ));
            workspace::combine_files(&project, dropped, target, window, cx)
        });
        assert!(is_offered);
        part.cx.simulate_prompt_answer("New Assembly");
        let assembly = part.file.with_file_name("plate-assembly.sc");
        part.wait_until("the second assembly is there", |_, _| assembly.exists());

        // A STEP file goes into the open part as a copy.
        let before = part
            .canvas
            .read_with(part.cx, |canvas, _| body_count(canvas));
        offer(&mut part, &step);
        part.cx.simulate_prompt_answer("Insert into bracket.sc");
        part.wait_until("the shape is inserted", |canvas, _| {
            body_count(canvas) == before + 1
        });

        // Opened on its own, it is saved as a part beside it.
        let project = part.project.clone();
        let path = part.wait_for_file(&step);
        let original = std::fs::read(&step).unwrap();
        let view = part.cx.update(|_, cx| {
            cx.new(|cx| WorkbenchView::<PartCanvas>::new(project.clone(), step.clone(), path, cx))
        });
        part.canvas = view.read_with(part.cx, |view, _| view.canvas().clone());
        part.view = view;
        part.wait_until("the shape is shown", |canvas, _| {
            canvas
                .part
                .as_ref()
                .is_some_and(|part| part.bodies.len() == 1)
        });
        part.view
            .read_with(part.cx, |view, cx| assert!(!view.is_dirty(cx)));
        part.change(
            "solid.box",
            json!({ "length": 5, "width": 5, "height": 50 }),
        );
        part.view
            .read_with(part.cx, |view, cx| assert!(view.is_dirty(cx)));
        let save = part.view.update_in(part.cx, |view, window, cx| {
            view.save(SaveOptions::default(), project, window, cx)
        });
        save.await.unwrap();
        assert!(step.with_extension("sc").exists());
        assert_eq!(std::fs::read(&step).unwrap(), original);
    }

    #[gpui::test]
    async fn test_a_cut_shows_what_it_takes_away(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.change(
            "solid.box",
            json!({ "length": 40, "width": 40, "height": 10, "corner": [0, 0, 0] }),
        );
        for (command, parameters) in [
            ("sketch.create", json!({ "plane": "XY" })),
            (
                "sketch.rectangle.two_point",
                json!({ "p0": [10, 10], "p1": [20, 30] }),
            ),
            ("sketch.finish", json!({})),
        ] {
            part.change(command, parameters);
        }
        part.wait_until("there is a body", |canvas, _| canvas.has_bodies());
        part.run(layout::EXTRUDE);
        part.wait_for_preview();
        part.canvas
            .read_with(part.cx, |canvas, _| assert!(canvas.tools.removed.is_none()));
        part.click_on("choice-cut");
        part.wait_for_preview();
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(canvas.tools.preview.as_ref().unwrap().bodies.len(), 1);
            let removed = canvas.tools.removed.as_ref().unwrap();
            let extent = removed.solid_extent().unwrap();
            assert_eq!((removed.bodies.len(), removed.faces.len()), (1, 6));
            assert_eq!(extent.min, [10., 10., 0.]);
            assert_eq!(extent.max[..2], [20., 30.]);
        });
        part.click_on("choice-join");
        part.wait_for_preview();
        part.canvas
            .read_with(part.cx, |canvas, _| assert!(canvas.tools.removed.is_none()));
        part.click_on("choice-cut");
        part.wait_for_preview();
        part.confirm();
        part.wait_until("the part has a hole", |canvas, _| {
            canvas.part.as_ref().unwrap().faces.len() > 6 && canvas.tools.removed.is_none()
        });
    }

    #[gpui::test]
    async fn test_shows_how_long_a_clicked_edge_is(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        add_box(&mut part, [-30., -20., 0.], [60., 40., 20.]);
        part.change(
            "solid.hole",
            json!({ "position": [0, 0, 20], "diameter": "8", "depth": "20" }),
        );
        part.look_down();
        let expect = |part: &mut TestPart, rows: &[(&str, &str)]| {
            part.wait_until("the edges are measured", |canvas, _| {
                let measured = canvas.measured_rows();
                let measured = measured.iter();
                let measured: Vec<_> = measured.map(|(name, size)| (&**name, &**size)).collect();
                measured == rows
            });
        };
        part.click_place([10., -20., 20.]);
        expect(&mut part, &[("Length", "60 mm")]);
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(canvas.measured_labels()[0].0, "60 mm");
        });

        part.click_place([4., 0., 20.]);
        expect(
            &mut part,
            &[("Length", "25.133 mm"), ("Diameter", "Ø 8 mm")],
        );

        part.click_place([10., -20., 20.]);
        part.extend_to([30., 5., 20.]);
        let two = [("Length 1", "60 mm"), ("Length 2", "40 mm")];
        let together = [
            ("Total Length", "100 mm"),
            ("Shortest Distance", "0 mm"),
            ("Angle", "90°"),
        ];
        expect(&mut part, &[&two[..], &together].concat());
        part.extend_to([10., 20., 20.]);
        let three = [("Length 3", "60 mm"), ("Total Length", "160 mm")];
        expect(&mut part, &[&two[..], &three].concat());

        // A face has no length, and nothing of the edges stays.
        part.click_place([20., 10., 20.]);
        expect(&mut part, &[]);

        // The size follows when the part changes.
        part.click_place([30., 5., 20.]);
        expect(&mut part, &[("Length", "40 mm")]);
        part.run("solid.fillet");
        part.wait_for_preview();
        part.confirm();
        part.look_down();
        part.click_place([10., 20., 20.]);
        part.wait_until("the shorter edge is measured", |canvas, _| {
            let rows = canvas.measured_rows();
            rows.first().is_some_and(|(_, size)| size != "60 mm")
        });

        // In an assembly the body is where its component is.
        part.change("component.from_bodies", json!({ "bodies": ["Body1"] }));
        part.look_down();
        part.click_place([-30., 5., 20.]);
        expect(&mut part, &[("Length", "40 mm")]);
    }

    #[gpui::test]
    async fn test_a_double_click_offers_the_tools_for_an_edge(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        part.change(
            "solid.box",
            json!({ "length": 20, "width": 20, "height": 10, "corner": [0, 0, 0] }),
        );
        part.wait_until("there is a body", |canvas, _| canvas.has_bodies());
        part.look_down();
        let double_click = |part: &mut TestPart, at: [f32; 2]| {
            let position = part.on_screen(at);
            for click_count in [1, 2] {
                part.cx.simulate_event(MouseDownEvent {
                    position,
                    button: MouseButton::Left,
                    click_count,
                    ..MouseDownEvent::default()
                });
                part.cx.simulate_event(MouseUpEvent {
                    position,
                    button: MouseButton::Left,
                    click_count,
                    ..MouseUpEvent::default()
                });
            }
            part.cx.run_until_parked();
        };
        double_click(&mut part, [10., 10.]);
        assert!(!part.shows_entry("Zoom to Fit"), "a face opens nothing");
        double_click(&mut part, [19.6, 10.]);
        for entry in ["Chamfer", "Axis Through Edge", "Plane at Angle"] {
            assert!(part.shows_entry(entry), "{entry} is missing");
        }
        part.click_on("MENU_ITEM-Fillet");
        part.wait_for_preview();
        part.confirm();
        part.wait_until("the edge is round", |canvas, _| {
            canvas.part.as_ref().unwrap().faces.len() == 7
        });
    }

    fn board(width: u32) -> String {
        format!(
            r#"(kicad_pcb
	(version 20241229)
	(generator "pcbnew")
	(generator_version "9.0")
	(general (thickness 1.6))
	(paper "A4")
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
	(net 0 "")
	(gr_rect (start 0 0) (end {width} 30) (stroke (width 0.1) (type solid)) (fill no)
		(layer "Edge.Cuts") (uuid "00000000-0000-4000-8000-000000000001"))
)
"#
        )
    }

    #[gpui::test]
    async fn test_assembles_designs_and_boards(cx: &mut TestAppContext) {
        let Some(mut part) = open_part(cx).await else {
            return;
        };
        let folder = part.file.parent().unwrap().to_owned();
        let executor = part.cx.executor();
        let plate = folder.join("plate.sc");
        let box_command = |height: u32| {
            json!({ "command": "solid.box", "params": {
                "length": 60, "width": 40, "height": height, "corner": [0, 0, 0],
            } })
        };
        let create = engineering_engine::solidcraft::create_part;
        create(vec![box_command(5)], false, &plate, &executor)
            .await
            .unwrap();
        std::fs::create_dir(folder.join("electronics")).unwrap();
        let board_file = folder.join("electronics/main.kicad_pcb");
        std::fs::write(&board_file, board(50)).unwrap();

        let insert = |part: &mut TestPart, command: &'static str, file: &std::path::Path| {
            part.run(command);
            part.wait_until("a file is asked for", |canvas, _| canvas.form().is_some());
            part.cx.run_until_parked();
            let file = file.to_owned();
            part.cx.simulate_path_prompt_response(|_| Some(vec![file]));
        };
        // A link to something outside the project would break elsewhere.
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = elsewhere.path().join("other.sc");
        std::fs::copy(&plate, &outside).unwrap();
        insert(&mut part, "component.insert_design", &outside);
        part.wait_until("the link is refused", |canvas, cx| {
            let notice = canvas.design.read(cx).notice_text();
            notice.is_some_and(|notice| notice.contains("outside this project"))
        });
        assert!(occurrence_names(&mut part).is_empty());

        insert(&mut part, "component.insert_design", &plate);
        part.wait_until("the plate is there", |canvas, _| body_count(canvas) == 1);
        insert(&mut part, "file.insert_gerber", &board_file);
        part.wait_until("the board is there", |canvas, _| {
            body_count(canvas) > 1 && canvas.components.occurrence_names().len() == 2
        });
        assert_eq!(occurrence_names(&mut part), ["plate:1", "main:1"]);
        let all_bodies = part
            .canvas
            .read_with(part.cx, |canvas, _| body_count(canvas));

        // Another copy, which a joint then holds where it is.
        let right_click_row = |part: &mut TestPart, selector: &'static str| {
            part.cx.run_until_parked();
            let at = part.cx.debug_bounds(selector).unwrap().center();
            let (right, none) = (MouseButton::Right, Modifiers::default());
            part.cx.simulate_mouse_down(at, right, none);
            part.cx.simulate_mouse_up(at, right, none);
            part.cx.run_until_parked();
        };
        part.wait_until("the links are known", |canvas, _| canvas.has_links());
        right_click_row(&mut part, "component-plate:1");
        assert!(part.shows_entry("Open plate.sc"));
        part.click_on("MENU_ITEM-Place Another Copy");
        part.wait_for_preview();
        part.confirm();
        part.wait_until("there are two plates", |canvas, _| {
            canvas.components.occurrence_names().len() == 3
        });
        assert_eq!(
            occurrence_names(&mut part),
            ["plate:1", "main:1", "plate:2"]
        );

        // A turn takes degrees.
        part.canvas.update_in(part.cx, |canvas, window, cx| {
            let name = "plate:2".into();
            canvas.start_named("occurrence.move", "occurrence", &name, window, cx);
        });
        part.wait_for_form();
        part.canvas.update_in(part.cx, |canvas, window, cx| {
            let form = canvas.form().unwrap().clone();
            form.update(cx, |form, cx| form.edit_named("angle", window, cx));
        });
        part.cx.run_until_parked();
        part.cx.simulate_input("90");
        part.wait_for_preview();
        part.confirm();
        let size_of = |canvas: &PartCanvas, name: &str| {
            let part = canvas.part.as_ref().unwrap();
            let name = SharedString::new(name);
            let bodies = part.bodies.iter();
            let bodies = bodies.filter(|body| body.within.contains(&name));
            let corners = bodies.flat_map(|body| part.indices[body.indices.clone()].iter());
            let corners = corners.map(|corner| part.vertices[*corner as usize].position);
            Extent::around(corners).unwrap().size().map(f32::round)
        };
        part.wait_until("the second plate is turned", |canvas, _| {
            size_of(canvas, "plate:2") == [40., 60., 5.]
        });
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(size_of(canvas, "plate:1"), [60., 40., 5.]);
        });

        right_click_row(&mut part, "component-main:1");
        part.click_on("MENU_ITEM-Hide main:1");
        part.wait_until("the board is hidden", |canvas, _| body_count(canvas) == 2);
        right_click_row(&mut part, "component-main:1");
        part.click_on("MENU_ITEM-Show main:1");
        part.wait_until("the board is back", |canvas, _| {
            body_count(canvas) == all_bodies + 1
        });

        part.change(
            "joint.as_built",
            json!({ "type": "rigid", "a": "main:1", "b": "plate:1" }),
        );
        part.change("explode.create", json!({ "name": "Apart" }));
        part.wait_until("the view is listed", |canvas, _| {
            !canvas.components.view_names().is_empty()
        });
        let height = |canvas: &PartCanvas| {
            let extent = canvas.part.as_ref().unwrap().solid_extent().unwrap();
            extent.size()
        };
        let together = part.canvas.read_with(part.cx, |canvas, _| height(canvas));
        part.click_on("exploded-Apart");
        part.wait_until("the parts are apart", |canvas, _| {
            height(canvas) != together && canvas.shows_exploded_view()
        });
        part.click_on("exploded-Apart");
        part.wait_until("the parts are together", |canvas, _| {
            height(canvas) == together
        });

        // The file of the board changes, and the design follows when asked to.
        part.canvas.read_with(part.cx, |canvas, _| {
            assert_eq!(size_of(canvas, "main:1")[0], 50.);
        });
        std::fs::write(&board_file, board(70)).unwrap();
        part.wait_until("the change is noticed", |canvas, cx| {
            let notice = canvas.design.read(cx).notice_text();
            notice.is_some_and(|notice| notice.starts_with("main has changed"))
        });
        part.click_on("update-links");
        part.wait_until("the board has grown", |canvas, _| {
            size_of(canvas, "main:1")[0] == 70.
        });
        part.wait_until("it says what was updated", |canvas, cx| {
            canvas.design.read(cx).notice_text() == Some("Updated main.")
        });

        let project = part.project.clone();
        let save = part.view.update_in(part.cx, |view, window, cx| {
            view.save(SaveOptions::default(), project, window, cx)
        });
        save.await.unwrap();
    }
}
