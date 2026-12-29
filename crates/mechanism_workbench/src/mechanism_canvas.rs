use std::sync::Arc;

use anyhow::Result;
use engineering_engine::{
    DesignDocument,
    simulator::{MECHANISMS, Simulator},
};
use engineering_workbench::{
    Applied as _, Design, DesignEvent, Discipline, Extent, Live, LiveCanvas, LiveFrame as _, Tool,
    ToolButton, Viewport, WorkbenchCanvas, ZoomIn, ZoomOut, ZoomToFit, grid_step, middle,
    render_scopes,
};
use gpui::{
    Entity, FocusHandle, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PinchEvent,
    Pixels, Point, ScrollDelta, ScrollEvent, Size, Subscription, Window, actions, canvas, deferred,
};
use serde_json::{Map, Value, json};
use ui::prelude::*;
use workspace::WorkbenchKind;

use crate::motion_graph::CurveEdit;
use crate::{
    apply::Preview,
    frame::{Frame, flipped},
    labels::TypedLength,
};

const ZOOM_STEP: f32 = 1.25;
const WHEEL_LINE: Pixels = px(20.);
/// How far a wheel turns to zoom by a factor of e, in points.
const SCROLL_PER_ZOOM: f32 = 200.;
/// How far from an item a click still hits it, in points.
const CLICK_REACH: f32 = 9.;
/// The room around a mechanism that is fitted, as a share of its size.
const MARGIN: f32 = 0.25;
/// What a canvas shows at least when it is fitted, in millimetres.
const SMALLEST_EXTENT: f32 = 100.;
const EMPTY_EXTENT: Extent = Extent {
    min: [-150., -100.],
    max: [150., 100.],
};

actions!(
    mechanism_workbench,
    [
        /// Runs the mechanism, or holds it still.
        ToggleRunning,
        /// Puts the mechanism back to where it starts.
        Reset,
        /// Moves the links with the mouse without changing the design.
        MoveByHand,
        /// Draws links from joint to joint.
        DrawLink,
        /// Adds joints to links.
        AddJoint,
        /// Fixes joints to the ground, or frees them.
        Ground,
        /// Lets joints slide along a line.
        Slider,
        /// Puts motors on fixed joints.
        Motor,
        /// Draws springs from joint to joint.
        Spring,
        /// Connects joints with toothed wheels.
        DrawGears,
        /// Moves a toothed bar with a wheel.
        DrawRack,
        /// Lifts a joint with a cam around another one.
        DrawCam,
        /// Draws the paths of joints.
        DrawPath,
        /// Deletes the selected items.
        Delete,
        /// Selects all items.
        SelectAll,
        /// Shows or hides the lengths of the links.
        ToggleLengths,
        /// Shows or hides the angles at the joints.
        ToggleAngles,
        /// Shows the solid parts that the mechanism can become.
        ApplyTo3D,
    ]
);

/// What a person did with the mouse since the last frame, in millimetres.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Input {
    Hover([f32; 2]),
    /// Whether it adds to the selection.
    Press([f32; 2], bool),
    Drag([f32; 2]),
    Release([f32; 2]),
}

impl Input {
    fn to_json(self) -> Value {
        match self {
            Self::Hover([x, y]) => json!({ "hover": [x, y] }),
            Self::Press([x, y], is_adding) => json!({ "press": [x, y, is_adding] }),
            Self::Drag([x, y]) => json!({ "drag": [x, y] }),
            Self::Release([x, y]) => json!({ "release": [x, y] }),
        }
    }
}

/// Adds an input to those that wait. Only the last of several moves counts.
fn queue(inputs: &mut Vec<Input>, input: Input) {
    match (inputs.last_mut(), input) {
        (Some(Input::Hover(last)), Input::Hover(position))
        | (Some(Input::Drag(last)), Input::Drag(position)) => *last = position,
        _ => inputs.push(input),
    }
}

pub struct MechanismCanvas {
    pub(crate) focus_handle: FocusHandle,
    live: Live<Frame>,
    /// Set when the first frame tells how large the mechanism is.
    viewport: Option<Viewport>,
    inputs: Vec<Input>,
    is_dragging: bool,
    /// Where the mouse was last while the middle button moves the view.
    panned_from: Option<Point<Pixels>>,
    pub(crate) preview: Option<Preview>,
    pub(crate) shows_lengths: bool,
    pub(crate) shows_angles: bool,
    pub(crate) typed_length: Option<TypedLength>,
    pub(crate) curve_edit: Option<CurveEdit>,
    /// Set when the field for a length closes, so that the keys work again.
    pub(crate) wants_focus: bool,
    _design_events: Subscription,
}

impl LiveCanvas for MechanismCanvas {
    type Frame = Frame;

    fn live(&self) -> &Live<Frame> {
        &self.live
    }

    fn live_mut(&mut self) -> &mut Live<Frame> {
        &mut self.live
    }

    fn frame_arguments(&mut self, _: &mut Context<Self>) -> Map<String, Value> {
        let scale = self.shown_viewport().scale();
        let inputs: Vec<_> = self.inputs.drain(..).map(Input::to_json).collect();
        Map::from_iter([
            ("reach".into(), json!(CLICK_REACH / scale)),
            ("grid".into(), json!(grid_step(scale))),
            ("inputs".into(), json!(inputs)),
        ])
    }

    fn has_inputs(&self) -> bool {
        !self.inputs.is_empty()
    }
}

/// The view that shows a whole mechanism and some room to draw around it.
fn fitted(extent: Option<Extent>, canvas: Size<Pixels>) -> Viewport {
    let extent = extent.map_or(EMPTY_EXTENT, |mut extent| {
        let [width, height] = extent.size();
        let missing = (SMALLEST_EXTENT - width.max(height)).max(0.) / 2.;
        extent.grow(missing + width.max(height) * MARGIN);
        extent
    });
    Viewport::fitting(extent, canvas)
}

impl MechanismCanvas {
    fn handle_design_event(&mut self, _: Entity<Design>, _: &DesignEvent, cx: &mut Context<Self>) {
        if !self.live.design.read(cx).is_ready(cx) {
            // A new process knows nothing of what was sent to the last one.
            self.live.forget_requests();
            self.is_dragging = false;
            self.panned_from = None;
            self.inputs.clear();
            self.typed_length = None;
            self.curve_edit = None;
        }
    }

    fn shown_viewport(&self) -> Viewport {
        self.viewport
            .unwrap_or_else(|| fitted(None, self.live.bounds.size))
    }

    fn input(&mut self, input: Input, cx: &mut Context<Self>) {
        queue(&mut self.inputs, input);
        self.live.retry();
        self.request_frame(cx);
    }

    fn toggle_running(&mut self, _: &ToggleRunning, _: &mut Window, cx: &mut Context<Self>) {
        self.send("run", json!({ "is_on": !self.live.is_running() }), cx);
    }

    fn tool(&self) -> Option<&str> {
        self.live.frame.as_ref()?.tool.as_deref()
    }

    fn take(&mut self, tool: Option<&str>, cx: &mut Context<Self>) {
        self.send("take", json!({ "tool": tool }), cx);
    }

    /// Takes a tool, or puts it back if it is in use.
    fn toggle_tool(&mut self, tool: &'static str, cx: &mut Context<Self>) {
        let is_in_use = self.tool() == Some(tool);
        self.take((!is_in_use).then_some(tool), cx);
    }

    fn has_selection(&self) -> bool {
        let frame = self.live.frame.as_ref();
        frame.is_some_and(|frame| !frame.selected.is_empty())
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.preview.is_some() {
            self.close_preview(cx);
        } else if self.tool().is_some() {
            self.take(None, cx);
        } else {
            self.send("select", json!([]), cx);
        }
    }

    fn delete(&mut self, _: &Delete, _: &mut Window, cx: &mut Context<Self>) {
        if self.has_selection() {
            self.change("delete", json!({}), cx);
        }
    }

    pub(crate) fn add_scope(&mut self, item: usize, quantity: &str, cx: &mut Context<Self>) {
        let arguments = json!({ "item": item, "quantity": quantity });
        self.change("add_scope", arguments, cx);
    }

    fn position(&self, position: Point<Pixels>) -> [f32; 2] {
        let bounds = self.live.bounds;
        let viewport = self.shown_viewport();
        flipped(viewport.position_at(position - bounds.origin, bounds.size))
    }

    fn change_viewport(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Viewport, Size<Pixels>),
    ) {
        let mut viewport = self.shown_viewport();
        change(&mut viewport, self.live.bounds.size);
        self.viewport = Some(viewport);
        cx.notify();
    }

    fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        self.change_viewport(cx, |viewport, size| {
            viewport.zoom(factor, middle(size), size)
        });
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(WHEEL_LINE);
        let is_wheel = matches!(event.delta, ScrollDelta::Lines(_));
        let position = event.position - self.live.bounds.origin;
        // As on the board, a trackpad pans and a wheel zooms.
        let is_zoom = is_wheel || event.modifiers.platform || event.modifiers.control;
        self.change_viewport(cx, |viewport, size| {
            if is_zoom {
                let factor = (f32::from(delta.y) / SCROLL_PER_ZOOM).exp();
                viewport.zoom(factor, position, size);
            } else {
                viewport.pan(delta);
            }
        });
        cx.stop_propagation();
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        let position = event.position - self.live.bounds.origin;
        self.change_viewport(cx, |viewport, size| {
            viewport.zoom(1. + event.delta, position, size)
        });
        cx.stop_propagation();
    }

    fn handle_press(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The press may start another link, which the length is not for.
        self.commit_length(cx);
        window.focus(&self.focus_handle, cx);
        if event.button == MouseButton::Middle {
            self.panned_from = Some(event.position);
            return;
        }
        if self
            .live
            .design
            .update(cx, |design, cx| design.begin_change(cx))
        {
            self.is_dragging = true;
            let position = self.position(event.position);
            self.input(Input::Press(position, event.modifiers.shift), cx);
        }
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(last) = &mut self.panned_from {
            if event.pressed_button == Some(MouseButton::Middle) {
                let delta = event.position - std::mem::replace(last, event.position);
                self.change_viewport(cx, |viewport, _| viewport.pan(delta));
                return;
            }
            self.panned_from = None;
        }
        let position = self.position(event.position);
        if !self.is_dragging {
            self.input(Input::Hover(position), cx);
        } else if event.pressed_button.is_some() {
            self.input(Input::Drag(position), cx);
        } else {
            // The button was released outside the window.
            self.is_dragging = false;
            self.input(Input::Release(position), cx);
        }
    }

    fn handle_release(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.button == MouseButton::Middle {
            self.panned_from = None;
        } else if std::mem::take(&mut self.is_dragging) {
            self.input(Input::Release(self.position(event.position)), cx);
        }
    }

    fn hint(&self) -> Option<(SharedString, Color)> {
        let frame = self.live.frame.as_ref()?;
        if let Some(stopped) = &frame.stopped {
            return Some((stopped.clone(), Color::Error));
        }
        let hint = match frame.tool.as_deref() {
            Some("link") => "Drag to draw a link. Type its length and press Enter. Escape stops.",
            Some("joint") => "Click a link to add a joint to it. Escape stops.",
            Some("ground") => "Click a joint to fix it to the ground, or to free it.",
            Some("slider") => "Click a joint to let it slide along a line, or to free it.",
            Some("motor") => "Click a fixed joint to turn a link there. Escape stops.",
            Some("spring") => "Drag from one joint to another. Escape stops.",
            Some("gears") => "Drag from the middle of one wheel to the middle of the other.",
            Some("rack") => "Drag from the middle of the wheel to the bar that it moves.",
            Some("cam") => "Drag from the middle of the cam to the joint that it lifts.",
            Some("trace") => "Click a joint to draw its path, or to stop that.",
            Some("hand") => "Drag a link to move it by hand. The design stays as it is.",
            Some(_) => return None,
            None if frame.joints.is_empty() => "Choose Link above and drag to draw the first link.",
            None if frame.is_running() => "Drag a link to pull it.",
            None => return None,
        };
        Some((hint.into(), Color::Muted))
    }

    fn render_hint(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let (hint, color) = self.hint()?;
        Some(
            div()
                .absolute()
                .left_2()
                .bottom_2()
                .px_2()
                .py_1()
                .elevation_2(cx)
                .child(Label::new(hint).size(LabelSize::Small).color(color)),
        )
    }

    fn tool_button(
        &self,
        tool: &'static str,
        icon: IconName,
        label: &'static str,
        action: impl gpui::Action,
    ) -> Tool {
        let is_active = self.tool() == Some(tool);
        Tool::Button(ToolButton::new(tool, icon, label, action).active(is_active))
    }
}

impl WorkbenchCanvas for MechanismCanvas {
    /// The canvas asks for its frames itself.
    type Scene = ();

    const DISCIPLINE: Discipline = Discipline {
        kind: WorkbenchKind::MechanismSimulation,
        engine_for: |design, _| {
            let file = design.to_path_buf();
            Ok((Arc::new(Simulator::locate(&MECHANISMS, file.clone())), file))
        },
        reads_extension: |extension| extension == "mechanism",
    };
    const NAME: &'static str = "MechanismView";
    const PANEL_TITLE: &'static str = "Simulation";

    fn new(design: Entity<Design>, focus_handle: FocusHandle, cx: &mut Context<Self>) -> Self {
        let design_events = cx.subscribe(&design, Self::handle_design_event);
        Self {
            focus_handle,
            live: Live::new(design),
            viewport: None,
            inputs: Vec::new(),
            is_dragging: false,
            panned_from: None,
            preview: None,
            shows_lengths: true,
            shows_angles: true,
            typed_length: None,
            curve_edit: None,
            wants_focus: false,
            _design_events: design_events,
        }
    }

    fn read_scene(_: &[u8]) -> Result<()> {
        Ok(())
    }

    fn scene_arguments(_: &DesignDocument) -> Value {
        Value::Null
    }

    fn show_scene(&mut self, _: Arc<()>, cx: &mut Context<Self>) {
        self.refresh_frame(cx);
        self.refresh_preview(cx);
        cx.notify();
    }

    fn register_actions(canvas: &Entity<Self>, view: Div, window: &Window) -> Div {
        macro_rules! tools {
            ($view:expr, $($action:ident => $tool:literal),*) => {
                $view$(.on_action(window.listener_for(canvas, |this, _: &$action, _, cx| {
                    this.toggle_tool($tool, cx)
                })))*
            };
        }
        tools!(
            view,
            MoveByHand => "hand",
            DrawLink => "link",
            AddJoint => "joint",
            Ground => "ground",
            Slider => "slider",
            Motor => "motor",
            Spring => "spring",
            DrawGears => "gears",
            DrawRack => "rack",
            DrawCam => "cam",
            DrawPath => "trace"
        )
        .on_action(window.listener_for(canvas, Self::toggle_running))
        .on_action(window.listener_for(canvas, |this, _: &Reset, _, cx| {
            this.send("reset", json!({}), cx)
        }))
        .on_action(window.listener_for(canvas, Self::delete))
        .on_action(window.listener_for(canvas, Self::preview_solid))
        .on_action(window.listener_for(canvas, |this, _: &SelectAll, _, cx| {
            this.send("select_all", json!({}), cx)
        }))
        .on_action(window.listener_for(canvas, |this, _: &ZoomIn, _, cx| {
            this.zoom_by(ZOOM_STEP, cx)
        }))
        .on_action(window.listener_for(canvas, |this, _: &ZoomOut, _, cx| {
            this.zoom_by(1. / ZOOM_STEP, cx)
        }))
        .on_action(window.listener_for(canvas, |this, _: &ZoomToFit, _, cx| {
            this.viewport = None;
            cx.notify();
        }))
        .on_action(
            window.listener_for(canvas, |this, _: &ToggleLengths, _, cx| {
                this.shows_lengths = !this.shows_lengths;
                cx.notify();
            }),
        )
        .on_action(
            window.listener_for(canvas, |this, _: &ToggleAngles, _, cx| {
                this.shows_angles = !this.shows_angles;
                cx.notify();
            }),
        )
        .on_action(window.listener_for(canvas, Self::cancel))
        .on_key_down(window.listener_for(canvas, Self::handle_key))
    }

    fn tools(&self, _: &Context<Self>) -> Vec<Tool> {
        let (icon, label) = if self.live.is_running() {
            (IconName::DebugPause, "Pause")
        } else {
            (IconName::PlayFilled, "Run")
        };
        let nothing_selected = (!self.has_selection()).then_some("Select something first");
        let frame = self.live.frame.as_ref();
        let at_start = frame
            .is_some_and(|frame| frame.is_at_start)
            .then_some("The mechanism is at its start");
        vec![
            Tool::Button(ToolButton::new("run", icon, label, ToggleRunning)),
            Tool::Button(
                ToolButton::new("reset", IconName::RotateCcw, "Reset", Reset).unavailable(at_start),
            ),
            self.tool_button("hand", IconName::HandMove, "Move by Hand", MoveByHand),
            Tool::Separator,
            self.tool_button("link", IconName::LinkageBar, "Link", DrawLink),
            self.tool_button("joint", IconName::LinkageJoint, "Joint", AddJoint),
            self.tool_button("ground", IconName::LinkageGround, "Ground", Ground),
            self.tool_button("slider", IconName::LinkageSlider, "Slider", Slider),
            self.tool_button("motor", IconName::Motor, "Motor", Motor),
            self.tool_button("spring", IconName::Spring, "Spring", Spring),
            self.tool_button("gears", IconName::LinkageGear, "Gears", DrawGears),
            self.tool_button("rack", IconName::LinkageRack, "Rack", DrawRack),
            self.tool_button("cam", IconName::LinkageCam, "Cam", DrawCam),
            self.tool_button("trace", IconName::JointPath, "Draw Path", DrawPath),
            Tool::Separator,
            Tool::Button(
                ToolButton::new("delete", IconName::Trash, "Delete", Delete)
                    .unavailable(nothing_selected),
            ),
            Tool::Separator,
            Tool::Button(
                ToolButton::new(
                    "apply-to-3d",
                    IconName::ForwardArrow,
                    "Apply to 3D…",
                    ApplyTo3D,
                )
                .active(self.preview.is_some()),
            ),
        ]
    }

    fn render_panel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.render_simulation(cx)
    }

    fn is_typing(&self, _: &App) -> bool {
        let preview = self.preview.as_ref();
        self.live.editing.is_some()
            || self.typed_length.is_some()
            || preview.is_some_and(Preview::is_typing)
    }
}

impl Render for MechanismCanvas {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.wants_focus) {
            window.focus(&self.focus_handle, cx);
        }
        let canvas_size = self.live.bounds.size;
        let frame = self
            .live
            .frame
            .clone()
            .filter(|_| canvas_size.width > px(0.) && canvas_size.height > px(0.));
        let labels = frame.map_or_else(Vec::new, |frame| {
            let viewport = *self
                .viewport
                .get_or_insert_with(|| fitted(frame.extent(), canvas_size));
            self.render_labels(&frame, viewport, cx)
        });
        let shows_angles = self.shows_angles;
        let this = cx.entity();
        let mut input = div()
            .id("mechanism-canvas")
            .size_full()
            .on_scroll(cx.listener(Self::handle_scroll))
            .on_pinch(cx.listener(Self::handle_pinch))
            .on_mouse_move(cx.listener(Self::handle_mouse_move));
        for button in [MouseButton::Left, MouseButton::Middle] {
            input = input
                .on_mouse_down(button, cx.listener(Self::handle_press))
                .on_mouse_up(button, cx.listener(Self::handle_release))
                .on_mouse_up_out(button, cx.listener(Self::handle_release));
        }
        let mechanism = canvas(
            |_, _, _| {},
            move |bounds, _, window, cx| {
                let shown = this.update(cx, |this, cx| {
                    this.prepare_paint(bounds, cx);
                    let frame = this.live.frame.clone()?;
                    let viewport = *this
                        .viewport
                        .get_or_insert_with(|| fitted(frame.extent(), bounds.size));
                    Some((frame, viewport))
                });
                if let Some((frame, viewport)) = shown {
                    frame.paint(bounds, viewport, shows_angles, window, cx);
                }
            },
        );
        let preview = self.render_preview(cx).map(|preview| {
            deferred(div().absolute().top_2().right_2().child(preview)).with_priority(1)
        });
        v_flex()
            .size_full()
            .child(
                div()
                    .relative()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(input.child(mechanism.size_full()))
                    .children(labels)
                    .children(self.render_hint(cx))
                    .children(preview),
            )
            .children(render_scopes(self, cx))
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use collections::HashSet;
    use engineering_workbench::{Undo, ValueKind, WorkbenchView};
    use gpui::{Modifiers, TestAppContext, VisualTestContext, point};
    use project::{
        Project,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use workspace::{Item as _, MultiWorkspace, item::SaveOptions};

    use super::*;

    #[test]
    fn test_only_the_last_of_several_moves_waits() {
        let mut inputs = Vec::new();
        for input in [
            Input::Hover([1., 1.]),
            Input::Hover([2., 2.]),
            Input::Press([2., 2.], true),
            Input::Drag([3., 3.]),
            Input::Drag([4., 4.]),
            Input::Release([4., 4.]),
        ] {
            queue(&mut inputs, input);
        }
        assert_eq!(
            inputs,
            [
                Input::Hover([2., 2.]),
                Input::Press([2., 2.], true),
                Input::Drag([4., 4.]),
                Input::Release([4., 4.]),
            ]
        );
    }

    struct TestMechanism<'a> {
        _folder: tempfile::TempDir,
        file: PathBuf,
        project: Entity<Project>,
        view: Entity<WorkbenchView<MechanismCanvas>>,
        canvas: Entity<MechanismCanvas>,
        cx: &'a mut VisualTestContext,
    }

    impl TestMechanism<'_> {
        fn wait_until(&mut self, what: &str, is_expected: impl Fn(&Frame) -> bool) {
            for _ in 0..500 {
                self.cx.run_until_parked();
                let is_reached = self.canvas.read_with(self.cx, |canvas, _| {
                    canvas.live.frame.as_deref().is_some_and(&is_expected)
                });
                if is_reached {
                    return;
                }
                // The engine is a real process, so the test clock cannot stand in.
                std::thread::sleep(Duration::from_millis(20));
            }
            self.canvas.read_with(self.cx, |canvas, cx| {
                let error = canvas.live.design.read(cx).error();
                panic!(
                    "waited in vain until {what}: {error:?} {:?}",
                    canvas.live.frame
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

        fn take(&mut self, action: impl gpui::Action, tool: &str) {
            self.act(action);
            self.wait_until("the tool is taken", |frame| {
                frame.tool.as_deref() == Some(tool)
            });
        }

        fn on_screen(&mut self, at: [f32; 2]) -> Point<Pixels> {
            self.canvas.read_with(self.cx, |canvas, _| {
                let viewport = canvas.shown_viewport();
                let [x, y] = flipped(at);
                let [left, top] = viewport.origin(canvas.live.bounds.size);
                let offset = [x - left, y - top].map(|side| px(side * viewport.scale()));
                canvas.live.bounds.origin + point(offset[0], offset[1])
            })
        }

        fn drag(&mut self, from: [f32; 2], to: [f32; 2]) {
            let (from, to) = (self.on_screen(from), self.on_screen(to));
            let (left, none) = (MouseButton::Left, Modifiers::default());
            self.cx.simulate_mouse_move(from, None, none);
            self.cx.simulate_mouse_down(from, left, none);
            self.cx.simulate_mouse_move(to, left, none);
            self.cx.simulate_mouse_up(to, left, none);
        }

        /// A crank, a coupler, and a rocker, with a motor at the crank.
        fn draw_four_bar(&mut self) {
            let [a, b, c, d] = [[-50., 0.], [-50., 30.], [40., 60.], [50., 0.]];
            self.take(DrawLink, "link");
            for (count, (from, to)) in [(a, b), (b, c), (c, d)].into_iter().enumerate() {
                self.drag(from, to);
                self.wait_until("the link is drawn", |frame| frame.links.len() == count + 1);
            }
            self.wait_until("the links share joints", |frame| frame.joints.len() == 4);
            self.take(Ground, "ground");
            for (count, at) in [a, d].into_iter().enumerate() {
                self.drag(at, at);
                self.wait_until("the joint is fixed", |frame| {
                    frame.joints.iter().filter(|joint| joint.is_fixed).count() == count + 1
                });
            }
            self.take(Motor, "motor");
            self.drag(a, a);
            self.wait_until("there is a motor", |frame| {
                frame.joints.iter().any(|joint| joint.motor.is_some())
            });
            self.take(DrawPath, "trace");
            self.drag(c, c);
            self.act(menu::Cancel);
            self.wait_until("the tool is put back", |frame| frame.tool.is_none());
        }

        async fn save(&mut self) {
            let project = self.project.clone();
            let saved = self.view.update_in(self.cx, |view, window, cx| {
                view.save(SaveOptions::default(), project, window, cx)
            });
            saved.await.unwrap();
            self.cx.run_until_parked();
            self.canvas.read_with(self.cx, |canvas, cx| {
                assert!(!canvas.live.design.read(cx).is_dirty(cx));
            });
        }
    }

    async fn open_mechanism(cx: &mut TestAppContext) -> Option<TestMechanism<'_>> {
        if std::env::var_os("ZEE_MECHANISM").is_none() {
            eprintln!("skipped: ZEE_MECHANISM is not set");
            return None;
        }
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
        let file = root.join("linkage.mechanism");
        MECHANISMS.create_design(&file).unwrap();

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
        let mut mechanism = TestMechanism {
            _folder: folder,
            file,
            project,
            view,
            canvas,
            cx,
        };
        mechanism.wait_until("the mechanism is shown", |_| true);
        Some(mechanism)
    }

    #[gpui::test]
    async fn test_draws_runs_and_changes_a_mechanism(cx: &mut TestAppContext) {
        let Some(mut mechanism) = open_mechanism(cx).await else {
            return;
        };
        mechanism.draw_four_bar();
        let start = mechanism.canvas.read_with(mechanism.cx, |canvas, _| {
            let frame = canvas.live.frame.clone().unwrap();
            frame
                .joints
                .iter()
                .map(|joint| joint.at)
                .collect::<Vec<_>>()
        });
        mechanism.act(ToggleRunning);
        mechanism.wait_until("the crank turns", |frame| {
            !frame.is_at_start
                && frame.stopped.is_none()
                && frame.joints[1].at != start[1]
                && frame.paths.iter().any(|path| path.len() > 2)
        });
        mechanism.act(Reset);
        mechanism.wait_until("it is back at the start", |frame| {
            frame.is_at_start
                && frame
                    .joints
                    .iter()
                    .map(|joint| joint.at)
                    .eq(start.iter().copied())
        });

        mechanism.act(menu::Cancel);
        mechanism.wait_until("nothing is selected", |frame| frame.selected.is_empty());
        let crank = mechanism.canvas.read_with(mechanism.cx, |canvas, _| {
            canvas.live.frame.as_ref().unwrap().links[0].id
        });
        let label: &'static str = Box::leak(format!("length-{crank}-10").into_boxed_str());
        let at = mechanism.cx.debug_bounds(label).unwrap().center();
        mechanism.cx.simulate_click(at, Modifiers::default());
        mechanism.cx.simulate_input("28");
        mechanism.cx.dispatch_action(menu::Confirm);
        mechanism.wait_until("the crank has the typed length", |frame| {
            frame.links[0].lengths[0].text == "28 mm"
        });
        mechanism.act(Undo);
        mechanism.wait_until("the crank is as before", |frame| {
            frame.links[0].lengths[0].text == "30 mm"
        });
        mechanism.act(ToggleLengths);
        mechanism.cx.run_until_parked();
        assert!(mechanism.cx.debug_bounds(label).is_none());

        // The middle of the crank.
        mechanism.drag([-50., 15.], [-50., 15.]);
        mechanism.wait_until("the crank is selected", |frame| frame.part.is_some());
        let (part, row) = mechanism.canvas.read_with(mechanism.cx, |canvas, _| {
            let frame = canvas.live.frame.as_ref().unwrap();
            let part = frame.part.as_ref().unwrap().part.index;
            let value = frame.part.as_ref().unwrap().part.values.iter();
            let length = value.clone().find(
                |value| matches!(&value.kind, ValueKind::Text { text } if text.starts_with("30")),
            );
            (part, length.unwrap().row)
        });
        mechanism.cx.run_until_parked();
        let field: &'static str = Box::leak(format!("part-{part}-value-{row}").into_boxed_str());
        let field = mechanism.cx.debug_bounds(field).unwrap().center();
        mechanism.cx.simulate_click(field, Modifiers::default());
        mechanism.cx.simulate_input("25");
        mechanism.cx.dispatch_action(menu::Confirm);
        let has_length = |frame: &Frame, length: f32| {
            let [a, b] = [frame.joints[0].at, frame.joints[1].at];
            ((a[0] - b[0]).hypot(a[1] - b[1]) - length).abs() < 1e-3
        };
        mechanism.wait_until("the crank is shorter", |frame| has_length(frame, 25.));
        mechanism.act(Undo);
        mechanism.wait_until("the crank is as before", |frame| has_length(frame, 30.));

        let (item, quantity) = mechanism.canvas.read_with(mechanism.cx, |canvas, _| {
            let frame = canvas.live.frame.as_ref().unwrap();
            let selected = frame.part.as_ref().unwrap();
            (selected.part.index, selected.quantities[0].id.clone())
        });
        mechanism.canvas.update(mechanism.cx, |canvas, cx| {
            canvas.add_scope(item, &quantity, cx)
        });
        mechanism.wait_until("there is a plot", |frame| frame.scopes.len() == 1);

        mechanism.save().await;
        let text = std::fs::read_to_string(&mechanism.file).unwrap();
        for expected in ["\"links\"", "\"motor\"", "\"is_traced\": true", "\"plots\""] {
            assert!(text.contains(expected), "no {expected} in {text}");
        }
    }

    #[gpui::test]
    async fn test_typed_lengths_define_links(cx: &mut TestAppContext) {
        let Some(mut mechanism) = open_mechanism(cx).await else {
            return;
        };
        let is_long = |index: usize, text: &'static str| {
            move |frame: &Frame| {
                let link = frame.links.get(index);
                link.is_some_and(|link| link.lengths[0].text == text)
            }
        };
        mechanism.take(DrawLink, "link");
        mechanism.drag([-50., 0.], [-50., 30.]);
        mechanism.wait_until("the link is drawn", is_long(0, "30 mm"));
        mechanism.cx.simulate_input("42.5");
        mechanism.cx.dispatch_action(menu::Confirm);
        mechanism.wait_until("the link has the typed length", is_long(0, "42.5 mm"));
        // The keys go to the canvas again without a click.
        mechanism.cx.simulate_input("40");
        mechanism.cx.dispatch_action(menu::Confirm);
        mechanism.wait_until("it changes once more", is_long(0, "40 mm"));

        // The button is still pressed while the length is typed.
        let (from, to) = (
            mechanism.on_screen([-50., 40.]),
            mechanism.on_screen([0., 40.]),
        );
        let (left, none) = (MouseButton::Left, Modifiers::default());
        mechanism.cx.simulate_mouse_move(from, None, none);
        mechanism.cx.simulate_mouse_down(from, left, none);
        mechanism.cx.simulate_mouse_move(to, left, none);
        mechanism.wait_until("a link is being drawn", |frame| {
            frame.drawn.is_some_and(|[from, to]| from != to)
        });
        mechanism.cx.simulate_input("70");
        mechanism.cx.dispatch_action(menu::Confirm);
        mechanism.wait_until("the link ends there", is_long(1, "70 mm"));
        mechanism.cx.simulate_mouse_up(to, left, none);
        mechanism.wait_until("they share a joint", |frame| {
            frame.links.len() == 2 && frame.joints.len() == 3 && frame.drawn.is_none()
        });

        mechanism.cx.simulate_input("9");
        mechanism.cx.dispatch_action(menu::Cancel);
        mechanism.cx.run_until_parked();
        mechanism.canvas.read_with(mechanism.cx, |canvas, _| {
            assert!(canvas.typed_length.is_none());
        });
        mechanism.wait_until("Escape leaves it", is_long(1, "70 mm"));
        mechanism.save().await;
    }

    #[gpui::test]
    async fn test_the_curve_of_a_motor_is_dragged(cx: &mut TestAppContext) {
        let Some(mut mechanism) = open_mechanism(cx).await else {
            return;
        };
        mechanism.draw_four_bar();
        mechanism.drag([-50., 0.], [-50., 0.]);
        mechanism.wait_until("the motor is selected", |frame| {
            // The link that was drawn last is selected until then.
            frame.part.as_ref().is_some_and(|part| {
                let mut values = part.part.values.iter();
                part.motion.is_none() && values.any(|value| value.name == "Limit Angle")
            })
        });
        mechanism.canvas.update(mechanism.cx, |canvas, cx| {
            let part = canvas.live.frame.as_ref().unwrap().part.as_ref().unwrap();
            let values = part.part.values.iter();
            let row = values
                .clone()
                .find(|value| value.name == "Limit Angle")
                .unwrap()
                .row;
            let arguments = json!({ "part": part.part.index, "row": row, "text": "1" });
            canvas.change("set_value", arguments, cx);
        });
        let has_points = |count: usize| {
            move |frame: &Frame| {
                let motion = frame.part.as_ref().and_then(|part| part.motion.as_ref());
                motion.is_some_and(|motion| motion.points.len() == count)
            }
        };
        mechanism.wait_until("it has a curve", has_points(4));
        mechanism.cx.run_until_parked();
        let graph = mechanism.cx.debug_bounds("motion-graph").unwrap();
        let (left, none) = (MouseButton::Left, Modifiers::default());
        // A new point in the middle, which is dragged down.
        let (from, to) = (graph.center(), graph.center() + point(px(0.), px(20.)));
        mechanism.cx.simulate_mouse_move(from, None, none);
        mechanism.cx.simulate_mouse_down(from, left, none);
        for step in [0.5, 1.] {
            let at = from + (to - from) * step;
            mechanism.cx.simulate_mouse_move(at, left, none);
        }
        mechanism.cx.simulate_mouse_up(to, left, none);
        mechanism.wait_until("the point is where it was dropped", |frame| {
            let motion = frame.part.as_ref().and_then(|part| part.motion.as_ref());
            motion.is_some_and(|motion| {
                motion.points.len() == 5
                    && (motion.points[2][0] - 0.5).abs() < 0.02
                    && motion.points[2][1] < 0.4
            })
        });
        mechanism.canvas.read_with(mechanism.cx, |canvas, _| {
            assert!(canvas.curve_edit.is_none());
        });
        mechanism.act(Undo);
        mechanism.wait_until("one undo takes the point away", has_points(4));
    }

    #[gpui::test]
    async fn test_draws_gears_and_a_cam(cx: &mut TestAppContext) {
        let Some(mut mechanism) = open_mechanism(cx).await else {
            return;
        };
        mechanism.act(DrawGears);
        mechanism.drag([-40., 0.], [20., 0.]);
        mechanism.wait_until("two wheels are drawn", |frame| {
            frame.wheels.len() == 2 && frame.links.len() == 2
        });
        mechanism.act(DrawCam);
        mechanism.drag([20., 0.], [20., 40.]);
        mechanism.wait_until("a cam lifts a rod", |frame| {
            frame.wheels.len() == 4 && frame.links.len() == 3
        });
        // The cam is selected, so its lift is shown and can be changed.
        let lift = |frame: &Frame, count: usize| {
            let motion = frame.part.as_ref().and_then(|part| part.motion.as_ref());
            motion.is_some_and(|motion| motion.points.len() == count)
        };
        mechanism.wait_until("its lift is shown", move |frame| lift(frame, 5));
        mechanism.cx.run_until_parked();
        let graph = mechanism.cx.debug_bounds("motion-graph").unwrap();
        // Between the end of the fall and the end of the turn.
        let at = graph.origin + point(graph.size.width * 0.92, graph.size.height * 0.5);
        mechanism.cx.simulate_click(at, Modifiers::default());
        mechanism.wait_until("the lift has another point", move |frame| lift(frame, 6));
        mechanism.act(Undo);
        mechanism.act(Undo);
        mechanism.wait_until("the cam is gone", |frame| {
            frame.wheels.len() == 2 && frame.links.len() == 2
        });
        mechanism.act(DrawRack);
        mechanism.drag([-40., 0.], [-40., -30.]);
        mechanism.wait_until("the first wheel moves a rack", |frame| {
            frame.wheels.len() == 3 && frame.links.len() == 3
        });
    }

    #[gpui::test]
    async fn test_solid_parts_are_created_only_when_accepted(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_SOLIDCRAFT").is_none() {
            eprintln!("skipped: ZEE_SOLIDCRAFT is not set");
            return;
        }
        let Some(mut mechanism) = open_mechanism(cx).await else {
            return;
        };
        mechanism.draw_four_bar();
        mechanism.save().await;
        let before = std::fs::read_to_string(&mechanism.file).unwrap();
        let file = mechanism.file.with_extension("sc");
        mechanism.act(ApplyTo3D);
        for _ in 0..500 {
            mechanism.cx.run_until_parked();
            let is_shown = |canvas: &MechanismCanvas, _: &App| canvas.preview.is_some();
            if mechanism.canvas.read_with(mechanism.cx, is_shown) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let thickness = mechanism.cx.debug_bounds("solid-size-0").unwrap().center();
        mechanism.cx.simulate_click(thickness, Modifiers::default());
        mechanism.cx.simulate_input("6");
        mechanism.cx.dispatch_action(menu::Confirm);
        mechanism.cx.run_until_parked();
        assert!(!file.exists());

        let created = mechanism.canvas.update(mechanism.cx, |canvas, cx| {
            assert_eq!(canvas.preview.as_ref().unwrap().sizes.frame_thickness, 6.);
            canvas.create_at(file.with_extension(""), cx)
        });
        assert_eq!(created.await.unwrap(), std::slice::from_ref(&file));
        assert!(file.is_file());
        mechanism.canvas.read_with(mechanism.cx, |canvas, _| {
            assert!(canvas.preview.is_none());
        });
        assert_eq!(std::fs::read_to_string(&mechanism.file).unwrap(), before);
    }

    #[gpui::test]
    async fn test_the_view_moves_without_the_mechanism(cx: &mut TestAppContext) {
        let Some(mut mechanism) = open_mechanism(cx).await else {
            return;
        };
        mechanism.draw_four_bar();
        mechanism.act(menu::Cancel);
        mechanism.wait_until("nothing is selected", |frame| frame.selected.is_empty());
        let before = mechanism.on_screen([0., 0.]);
        let from = mechanism.on_screen([-50., 15.]);
        let moved = point(px(40.), px(25.));
        let (middle, none) = (MouseButton::Middle, Modifiers::default());
        mechanism.cx.simulate_mouse_down(from, middle, none);
        mechanism.cx.simulate_mouse_move(from + moved, middle, none);
        mechanism.cx.simulate_mouse_up(from + moved, middle, none);
        let shown = mechanism.on_screen([0., 0.]) - before - moved;
        assert!(
            shown.x.abs() < px(0.1) && shown.y.abs() < px(0.1),
            "{shown:?}"
        );
        mechanism.wait_until("nothing is selected", |frame| {
            frame.selected.is_empty() && frame.links.len() == 3
        });
        // Leaves no copy of unsaved work in the folder of the user.
        mechanism.save().await;
    }
}
