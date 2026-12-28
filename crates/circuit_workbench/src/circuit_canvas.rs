use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use engineering_engine::{DesignDocument, EngineSession, circuitjs::CircuitJs};
use engineering_workbench::{
    Design, DesignEvent, Discipline, FieldEditor, SearchChoice, SearchPicker, Tool, ToolButton,
    WorkbenchCanvas, ZoomIn, ZoomOut, ZoomToFit, search_picker,
};
use gpui::{
    Bounds, DismissEvent, Entity, FocusHandle, Focusable as _, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PinchEvent, Pixels, Point, ScrollDelta,
    ScrollEvent, Subscription, Task, Window, actions, canvas, deferred,
};
use serde_json::{Value, json};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::prelude::*;
use workspace::WorkbenchKind;

use crate::{
    apply::Preview,
    frame::{Frame, Palette, character_widths},
    scope_view::{SCOPE_HEIGHT, ScopeCursor},
};

/// The simulator catches up with the time between two frames. After a pause,
/// such as while the tab was hidden, it goes on from where it was instead.
const LONGEST_STEP: Duration = Duration::from_millis(100);
const ZOOM_STEP: f32 = 1.25;
const WHEEL_LINE: Pixels = px(20.);
/// How far a wheel turns to zoom by a factor of e, in points.
const SCROLL_PER_ZOOM: f32 = 200.;

const SHIFT: u32 = 1;
const CONTROL: u32 = 2;
const ALT: u32 = 4;

actions!(
    circuit_workbench,
    [
        /// Runs the circuit, or holds it still.
        ToggleRunning,
        /// Starts the circuit again from time zero.
        Reset,
        /// Draws wires.
        Wire,
        /// Places resistors.
        Resistor,
        /// Places capacitors.
        Capacitor,
        /// Places inductors.
        Inductor,
        /// Places voltage sources.
        VoltageSource,
        /// Places grounds.
        Ground,
        /// Places switches.
        Switch,
        /// Places diodes.
        Diode,
        /// Looks for a part to place.
        PlacePart,
        /// Copies the selected parts.
        Duplicate,
        /// Deletes the selected parts.
        Delete,
        /// Selects all parts.
        SelectAll,
        /// Shows the voltage and the current of the selected part over time.
        AddScope,
        /// Shows the KiCad schematic that the circuit can become.
        ApplyToSchematic,
    ]
);

/// What a person did with the mouse since the last frame.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Input {
    Hover([f32; 2]),
    Press([f32; 2], u32),
    Drag([f32; 2]),
    Release([f32; 2]),
    Pan([f32; 2]),
    Zoom(f32, [f32; 2]),
    Fit,
}

impl Input {
    fn to_json(self) -> Value {
        match self {
            Self::Hover([x, y]) => json!({ "hover": [x, y] }),
            Self::Press([x, y], modifiers) => json!({ "press": [x, y, modifiers] }),
            Self::Drag([x, y]) => json!({ "drag": [x, y] }),
            Self::Release([x, y]) => json!({ "release": [x, y] }),
            Self::Pan([x, y]) => json!({ "pan": [x, y] }),
            Self::Zoom(factor, [x, y]) => json!({ "zoom": [factor, x, y] }),
            Self::Fit => json!("fit"),
        }
    }
}

/// Adds an input to those that wait. Only the last of several moves counts.
fn queue(inputs: &mut Vec<Input>, input: Input) {
    match (inputs.last_mut(), input) {
        (Some(Input::Hover(last)), Input::Hover(position))
        | (Some(Input::Drag(last)), Input::Drag(position)) => *last = position,
        (Some(Input::Pan(last)), Input::Pan(delta)) => {
            *last = [last[0] + delta[0], last[1] + delta[1]];
        }
        _ => inputs.push(input),
    }
}

/// A move of a slider that waits until the simulator has made the last one.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Slide {
    index: usize,
    position: f32,
    is_first: bool,
}

pub struct CircuitCanvas {
    pub(crate) design: Entity<Design>,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) frame: Option<Arc<Frame>>,
    inputs: Vec<Input>,
    bounds: Bounds<Pixels>,
    last_frame_at: Option<Instant>,
    /// The frame that the simulator works on. It gets one request at a time,
    /// so that it cannot fall behind.
    frame_request: Option<Task<()>>,
    /// Set after a frame failed, so that it is not asked for again and again.
    has_failed: bool,
    has_sent_widths: bool,
    is_refreshing: bool,
    is_dragging: bool,
    /// Where the mouse was last while the middle button moves the view.
    panned_from: Option<Point<Pixels>>,
    /// The part and the row of the value that a person types.
    pub(crate) editing: Option<(usize, FieldEditor)>,
    search: Option<(Entity<SearchPicker>, Subscription)>,
    is_sliding: bool,
    next_slide: Option<Slide>,
    pub(crate) scope_cursor: Option<ScopeCursor>,
    pub(crate) preview: Option<Preview>,
    _design_events: Subscription,
}

impl CircuitCanvas {
    pub(crate) fn session(&self, cx: &App) -> Option<Entity<EngineSession>> {
        let design = self.design.read(cx);
        design.session().filter(|_| design.is_ready(cx)).cloned()
    }

    fn handle_design_event(&mut self, _: Entity<Design>, _: &DesignEvent, cx: &mut Context<Self>) {
        if !self.design.read(cx).is_ready(cx) {
            // A new process knows nothing of what was sent to the last one.
            self.frame_request = None;
            self.has_sent_widths = false;
            self.has_failed = false;
            self.is_dragging = false;
            self.panned_from = None;
            self.is_sliding = false;
            self.next_slide = None;
            self.editing = None;
            self.inputs.clear();
        }
    }

    fn input(&mut self, input: Input, cx: &mut Context<Self>) {
        queue(&mut self.inputs, input);
        self.has_failed = false;
        self.request_frame(cx);
    }

    /// Lets the simulator go on and asks what it shows then.
    pub(crate) fn request_frame(&mut self, cx: &mut Context<Self>) {
        let size = self.bounds.size.map(f32::from);
        if self.frame_request.is_some() || self.has_failed || size.width <= 0. || size.height <= 0.
        {
            return;
        }
        let Some(session) = self.session(cx) else {
            return;
        };
        if !self.has_sent_widths {
            self.has_sent_widths = true;
            let font = &ThemeSettings::get_global(cx).ui_font;
            let widths = character_widths(font, cx.text_system());
            self.send("widths", Value::Object(widths), cx);
        }
        let now = Instant::now();
        let elapsed = self
            .last_frame_at
            .replace(now)
            .map_or(Duration::ZERO, |last| (now - last).min(LONGEST_STEP));
        let inputs: Vec<_> = self.inputs.drain(..).map(Input::to_json).collect();
        let scope_count = self.frame.as_ref().map_or(1, |frame| frame.scopes.len());
        let request = json!({
            "elapsed": elapsed.as_secs_f64() * 1e3,
            "size": [size.width, size.height],
            "scope_size": [
                (size.width / scope_count.max(1) as f32) as i32,
                f32::from(SCOPE_HEIGHT) as i32,
            ],
            "inputs": inputs,
        });
        let frame = session.update(cx, |session, cx| {
            session.query_as::<Frame>("frame", request, cx)
        });
        self.frame_request = Some(cx.spawn(async move |this, cx| {
            let frame = frame.await;
            let shown = this.update(cx, |this, cx| {
                this.frame_request = None;
                match frame {
                    Ok(frame) => this.show_frame(frame, cx),
                    Err(error) => {
                        this.has_failed = true;
                        if this.design.read(cx).is_ready(cx) {
                            this.show_error(&error, cx);
                        }
                    }
                }
            });
            if let Err(error) = shown {
                log::debug!("the circuit closed before it was drawn: {error}");
            }
        }));
    }

    fn show_frame(&mut self, frame: Frame, cx: &mut Context<Self>) {
        let is_other_count = self
            .frame
            .as_ref()
            .is_none_or(|last| last.scopes.len() != frame.scopes.len());
        let is_edited_part_shown = self.editing.as_ref().is_none_or(|(part, _)| {
            frame
                .part
                .as_ref()
                .is_some_and(|shown| shown.index == *part)
        });
        if !is_edited_part_shown {
            self.editing = None;
        }
        self.refresh_state(frame.revision, cx);
        self.frame = Some(Arc::new(frame));
        // The scopes share the width, so they have to be laid out again.
        if !self.inputs.is_empty() || is_other_count {
            self.request_frame(cx);
        }
        cx.notify();
    }

    /// Drawing changes the circuit without a command, so the session has to be
    /// told to look at what can be undone and saved.
    fn refresh_state(&mut self, revision: u64, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        if self.is_refreshing || session.read(cx).state().revision == revision {
            return;
        }
        self.is_refreshing = true;
        let refreshed = session.update(cx, |session, cx| session.run("state", json!({}), cx));
        cx.spawn(async move |this, cx| {
            let refreshed = refreshed.await;
            let shown = this.update(cx, |this, cx| {
                this.is_refreshing = false;
                if let Err(error) = refreshed {
                    this.show_error(&error, cx);
                }
            });
            if let Err(error) = shown {
                log::debug!("the circuit closed before its state was read: {error}");
            }
        })
        .detach();
    }

    pub(crate) fn show_error(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.design
            .update(cx, |design, cx| design.show_error(error, cx));
    }

    /// Sends a command that does not change the circuit, then shows the result.
    pub(crate) fn send(&mut self, command: &'static str, arguments: Value, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let sent = session.update(cx, |session, cx| session.query(command, arguments, cx));
        cx.spawn(async move |this, cx| {
            let sent = sent.await;
            let shown = this.update(cx, |this, cx| {
                if let Err(error) = sent {
                    this.show_error(&error.context(command), cx);
                }
                this.has_failed = false;
                this.request_frame(cx);
            });
            if let Err(error) = shown {
                log::debug!("the circuit closed before {command} ended: {error}");
            }
        })
        .detach();
    }

    /// Runs a command that changes the circuit. The view asks for a new scene
    /// after it, which brings a new frame.
    pub(crate) fn change(&mut self, command: &str, arguments: Value, cx: &mut Context<Self>) {
        self.design
            .update(cx, |design, cx| design.change(command, arguments, cx))
            .detach();
    }

    pub(crate) fn slide(
        &mut self,
        index: usize,
        position: f32,
        is_first: bool,
        cx: &mut Context<Self>,
    ) {
        // The start of a drag makes the step to undo, so it must not be lost
        // when a later move replaces one that waits.
        let is_first = is_first || self.next_slide.is_some_and(|slide| slide.is_first);
        self.next_slide = Some(Slide {
            index,
            position,
            is_first,
        });
        self.send_slide(cx);
    }

    fn send_slide(&mut self, cx: &mut Context<Self>) {
        if self.is_sliding {
            return;
        }
        let Some(slide) = self.next_slide.take() else {
            return;
        };
        self.is_sliding = true;
        let arguments = json!({
            "index": slide.index,
            "position": slide.position,
            "is_first": slide.is_first,
        });
        let slid = self
            .design
            .update(cx, |design, cx| design.change("slide", arguments, cx));
        cx.spawn(async move |this, cx| {
            slid.await;
            let next = this.update(cx, |this, cx| {
                this.is_sliding = false;
                this.send_slide(cx);
            });
            if let Err(error) = next {
                log::debug!("the circuit closed while a slider moved: {error}");
            }
        })
        .detach();
    }

    fn is_running(&self) -> bool {
        self.frame.as_ref().is_some_and(|frame| frame.is_running)
    }

    fn toggle_running(&mut self, _: &ToggleRunning, _: &mut Window, cx: &mut Context<Self>) {
        self.send("run", json!({ "is_on": !self.is_running() }), cx);
    }

    fn place(&mut self, class: Option<&str>, cx: &mut Context<Self>) {
        self.send("place", json!({ "class": class }), cx);
    }

    /// Takes a tool, or puts it back if it is in use.
    fn toggle_tool(&mut self, class: &'static str, cx: &mut Context<Self>) {
        let is_in_use = self.placing() == Some(class);
        self.place((!is_in_use).then_some(class), cx);
    }

    fn placing(&self) -> Option<&str> {
        self.frame.as_ref()?.placing.as_deref()
    }

    fn selected_part(&self) -> Option<&crate::frame::Part> {
        self.frame.as_ref()?.part.as_ref()
    }

    fn has_selection(&self) -> bool {
        let frame = self.frame.as_ref();
        frame.is_some_and(|frame| !frame.selected.is_empty())
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.preview.is_some() {
            self.preview = None;
            cx.notify();
        } else if self.placing().is_some() {
            self.place(None, cx);
        } else {
            self.send("select", json!([]), cx);
        }
    }

    fn delete(&mut self, _: &Delete, _: &mut Window, cx: &mut Context<Self>) {
        if self.has_selection() {
            self.change("delete", json!({}), cx);
        }
    }

    fn duplicate(&mut self, _: &Duplicate, _: &mut Window, cx: &mut Context<Self>) {
        if self.has_selection() {
            self.change("duplicate", json!({}), cx);
        }
    }

    fn add_scope(&mut self, _: &AddScope, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(part) = self.selected_part().filter(|part| part.can_scope) {
            let index = json!({ "index": part.index });
            self.change("add_scope", index, cx);
        }
    }

    fn search_parts(&mut self, _: &PlacePart, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        let choices: Vec<_> = session
            .read(cx)
            .commands()
            .iter()
            .map(|command| SearchChoice {
                id: command.name.clone(),
                label: command.title.clone(),
                detail: command.group.clone(),
            })
            .collect();
        let this = cx.weak_entity();
        let picker = search_picker(
            "Search parts…",
            move |text, _| Task::ready(Ok(matching(&choices, &text))),
            move |choice, _, cx| {
                let placed = this.update(cx, |this, cx| this.place(Some(&choice.id), cx));
                if let Err(error) = placed {
                    log::debug!("the circuit closed before the choice: {error}");
                }
            },
            window,
            cx,
        );
        window.focus(&picker.focus_handle(cx), cx);
        let dismissed =
            cx.subscribe_in(&picker, window, |this, _, _: &DismissEvent, window, cx| {
                this.search = None;
                window.focus(&this.focus_handle, cx);
                cx.notify();
            });
        self.search = Some((picker, dismissed));
        cx.notify();
    }

    fn position(&self, position: Point<Pixels>) -> [f32; 2] {
        let position = position - self.bounds.origin;
        [position.x.into(), position.y.into()]
    }

    fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        let middle = self.position(self.bounds.center());
        self.input(Input::Zoom(factor, middle), cx);
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(WHEEL_LINE);
        let is_wheel = matches!(event.delta, ScrollDelta::Lines(_));
        // As on the board, a trackpad pans and a wheel zooms.
        if is_wheel || event.modifiers.platform || event.modifiers.control {
            let factor = (f32::from(delta.y) / SCROLL_PER_ZOOM).exp();
            self.input(Input::Zoom(factor, self.position(event.position)), cx);
        } else {
            self.input(Input::Pan([delta.x.into(), delta.y.into()]), cx);
        }
        cx.stop_propagation();
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        let position = self.position(event.position);
        self.input(Input::Zoom(1. + event.delta, position), cx);
        cx.stop_propagation();
    }

    fn handle_press(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if event.button == MouseButton::Middle {
            self.panned_from = Some(event.position);
            return;
        }
        if self.design.update(cx, |design, cx| design.begin_change(cx)) {
            self.is_dragging = true;
            let modifiers = modifier_bits(event.modifiers);
            self.input(Input::Press(self.position(event.position), modifiers), cx);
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
                self.input(Input::Pan([delta.x.into(), delta.y.into()]), cx);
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

    /// Notes where the canvas is, and keeps a circuit going that runs. A tab
    /// that is hidden is not painted, so its circuit waits.
    fn prepare_paint(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        let is_resized = self.bounds.size != bounds.size;
        self.bounds = bounds;
        if is_resized || self.is_running() {
            self.request_frame(cx);
        }
    }

    fn hint(&self, cx: &App) -> Option<(SharedString, Color)> {
        let is_empty = self.design.read(cx).document(cx)?.item_count == 0;
        let frame = self.frame.as_ref()?;
        if let Some(stopped) = &frame.stopped {
            return Some((stopped.clone(), Color::Error));
        }
        let hint = match frame.placing.as_deref() {
            Some("WireElm") => "Drag from one connection to another. Escape stops.",
            Some(_) => "Click to place, or drag to choose the direction. Escape stops.",
            None if is_empty => "Choose a part above to start the circuit.",
            None => return None,
        };
        Some((hint.into(), Color::Muted))
    }

    fn render_hint(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        let (hint, color) = self.hint(cx)?;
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

    fn part_button(
        &self,
        id: &'static str,
        icon: IconName,
        label: &'static str,
        class: &'static str,
        action: impl gpui::Action,
    ) -> Tool {
        let is_active = self.placing() == Some(class);
        Tool::Button(ToolButton::new(id, icon, label, action).active(is_active))
    }
}

fn modifier_bits(modifiers: Modifiers) -> u32 {
    [
        (modifiers.shift, SHIFT),
        (modifiers.control, CONTROL),
        (modifiers.alt, ALT),
    ]
    .into_iter()
    .filter_map(|(is_held, bit)| is_held.then_some(bit))
    .sum()
}

/// The choices that have all words of a search in their name or their group.
fn matching(choices: &[SearchChoice], text: &str) -> Vec<SearchChoice> {
    let text = text.to_lowercase();
    choices
        .iter()
        .filter(|choice| {
            let searched = format!("{} {}", choice.label, choice.detail).to_lowercase();
            text.split_whitespace().all(|word| searched.contains(word))
        })
        .cloned()
        .collect()
}

impl WorkbenchCanvas for CircuitCanvas {
    /// The canvas asks for its frames itself.
    type Scene = ();

    const DISCIPLINE: Discipline = Discipline {
        kind: WorkbenchKind::ElectronicsSimulation,
        engine_for: |design| {
            let file = design.to_path_buf();
            Ok((Arc::new(CircuitJs::locate(file.clone())), file))
        },
        reads_extension: |extension| extension == "circuit",
    };
    const NAME: &'static str = "CircuitView";
    const PANEL_TITLE: &'static str = "Simulation";

    fn new(design: Entity<Design>, focus_handle: FocusHandle, cx: &mut Context<Self>) -> Self {
        let design_events = cx.subscribe(&design, Self::handle_design_event);
        Self {
            design,
            focus_handle,
            frame: None,
            inputs: Vec::new(),
            bounds: Bounds::default(),
            last_frame_at: None,
            frame_request: None,
            has_failed: false,
            has_sent_widths: false,
            is_refreshing: false,
            is_dragging: false,
            panned_from: None,
            editing: None,
            search: None,
            is_sliding: false,
            next_slide: None,
            scope_cursor: None,
            preview: None,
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
        self.has_failed = false;
        self.request_frame(cx);
        cx.notify();
    }

    fn register_actions(canvas: &Entity<Self>, view: Div, window: &Window) -> Div {
        macro_rules! tools {
            ($view:expr, $($action:ident => $class:literal),*) => {
                $view$(.on_action(window.listener_for(canvas, |this, _: &$action, _, cx| {
                    this.toggle_tool($class, cx)
                })))*
            };
        }
        tools!(
            view,
            Wire => "WireElm",
            Resistor => "ResistorElm",
            Capacitor => "CapacitorElm",
            Inductor => "InductorElm",
            VoltageSource => "DCVoltageElm",
            Ground => "GroundElm",
            Switch => "SwitchElm",
            Diode => "DiodeElm"
        )
        .on_action(window.listener_for(canvas, Self::toggle_running))
        .on_action(window.listener_for(canvas, |this, _: &Reset, _, cx| {
            this.send("reset", json!({}), cx)
        }))
        .on_action(window.listener_for(canvas, Self::search_parts))
        .on_action(window.listener_for(canvas, Self::duplicate))
        .on_action(window.listener_for(canvas, Self::delete))
        .on_action(window.listener_for(canvas, |this, _: &SelectAll, _, cx| {
            this.send("select_all", json!({}), cx)
        }))
        .on_action(window.listener_for(canvas, Self::add_scope))
        .on_action(window.listener_for(canvas, Self::preview_schematic))
        .on_action(window.listener_for(canvas, |this, _: &ZoomIn, _, cx| {
            this.zoom_by(ZOOM_STEP, cx)
        }))
        .on_action(window.listener_for(canvas, |this, _: &ZoomOut, _, cx| {
            this.zoom_by(1. / ZOOM_STEP, cx)
        }))
        .on_action(window.listener_for(canvas, |this, _: &ZoomToFit, _, cx| {
            this.input(Input::Fit, cx)
        }))
        .on_action(window.listener_for(canvas, Self::cancel))
    }

    fn tools(&self, _: &Context<Self>) -> Vec<Tool> {
        let (icon, label) = if self.is_running() {
            (IconName::DebugPause, "Pause")
        } else {
            (IconName::PlayFilled, "Run")
        };
        let nothing_selected = (!self.has_selection()).then_some("Select a part first");
        let no_scope = match self.selected_part() {
            None => Some("Select one part first"),
            Some(part) if !part.can_scope => Some("This part has nothing to measure"),
            Some(_) => None,
        };
        vec![
            Tool::Button(ToolButton::new("run", icon, label, ToggleRunning)),
            Tool::Button(ToolButton::new(
                "reset",
                IconName::RotateCcw,
                "Reset",
                Reset,
            )),
            Tool::Separator,
            self.part_button("wire", IconName::Wire, "Wire", "WireElm", Wire),
            self.part_button(
                "resistor",
                IconName::Resistor,
                "Resistor",
                "ResistorElm",
                Resistor,
            ),
            self.part_button(
                "capacitor",
                IconName::Capacitor,
                "Capacitor",
                "CapacitorElm",
                Capacitor,
            ),
            self.part_button(
                "inductor",
                IconName::Inductor,
                "Inductor",
                "InductorElm",
                Inductor,
            ),
            self.part_button(
                "voltage-source",
                IconName::VoltageSource,
                "Voltage Source",
                "DCVoltageElm",
                VoltageSource,
            ),
            self.part_button(
                "ground",
                IconName::GroundSymbol,
                "Ground",
                "GroundElm",
                Ground,
            ),
            self.part_button(
                "switch",
                IconName::ToggleSwitch,
                "Switch",
                "SwitchElm",
                Switch,
            ),
            self.part_button("diode", IconName::Diode, "Diode", "DiodeElm", Diode),
            Tool::Button(
                ToolButton::new("place-part", IconName::Plus, "Place Part…", PlacePart)
                    .active(self.search.is_some()),
            ),
            Tool::Separator,
            Tool::Button(
                ToolButton::new("duplicate", IconName::Copy, "Duplicate", Duplicate)
                    .unavailable(nothing_selected),
            ),
            Tool::Button(
                ToolButton::new("delete", IconName::Trash, "Delete", Delete)
                    .unavailable(nothing_selected),
            ),
            Tool::Separator,
            Tool::Button(
                ToolButton::new(
                    "add-scope",
                    IconName::Oscilloscope,
                    "Add to Scope",
                    AddScope,
                )
                .unavailable(no_scope),
            ),
            Tool::Separator,
            Tool::Button(
                ToolButton::new(
                    "apply-to-schematic",
                    IconName::ForwardArrow,
                    "Apply to Schematic…",
                    ApplyToSchematic,
                )
                .active(self.preview.is_some()),
            ),
        ]
    }

    fn render_panel(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.render_simulation(cx)
    }

    fn is_typing(&self, _: &App) -> bool {
        self.editing.is_some() || self.search.is_some()
    }
}

impl Render for CircuitCanvas {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let colors = cx.theme().colors();
        let palette = Palette {
            text: colors.text,
            muted: colors.text_muted,
            accent: colors.text_accent,
            is_light: cx.theme().appearance().is_light(),
        };
        let font = ThemeSettings::get_global(cx).ui_font.clone();
        let mut input = div()
            .id("circuit-canvas")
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
        let circuit = canvas(
            |_, _, _| {},
            move |bounds, _, window, cx| {
                let frame = this.update(cx, |this, cx| {
                    this.prepare_paint(bounds, cx);
                    this.frame.clone()
                });
                if let Some(frame) = frame {
                    frame.paint(bounds, palette, font, window, cx);
                }
            },
        );
        let search = self.search.as_ref().map(|(search, _)| {
            deferred(
                div()
                    .absolute()
                    .top_2()
                    .left_2()
                    .occlude()
                    .debug_selector(|| "search-list".into())
                    .child(search.clone()),
            )
            .with_priority(1)
        });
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
                    .child(input.child(circuit.size_full()))
                    .children(self.render_hint(cx))
                    .children(search)
                    .children(preview),
            )
            .children(self.render_scopes(cx))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use collections::HashSet;
    use engineering_workbench::{Undo, WorkbenchView};
    use gpui::{TestAppContext, VisualTestContext, point};
    use project::{
        Project,
        trusted_worktrees::{self, PathTrust, TrustedWorktrees},
    };
    use workspace::{Item as _, MultiWorkspace, Workspace, item::SaveOptions};

    use super::*;
    use crate::frame::ValueKind;

    #[test]
    fn test_only_the_last_of_several_moves_waits() {
        let mut inputs = Vec::new();
        for input in [
            Input::Hover([1., 1.]),
            Input::Hover([2., 2.]),
            Input::Press([2., 2.], 0),
            Input::Drag([3., 3.]),
            Input::Drag([4., 4.]),
            Input::Release([4., 4.]),
            Input::Pan([1., 2.]),
            Input::Pan([3., 4.]),
        ] {
            queue(&mut inputs, input);
        }
        assert_eq!(
            inputs,
            [
                Input::Hover([2., 2.]),
                Input::Press([2., 2.], 0),
                Input::Drag([4., 4.]),
                Input::Release([4., 4.]),
                Input::Pan([4., 6.]),
            ]
        );
    }

    #[test]
    fn test_a_search_finds_parts_by_name_and_group() {
        let choice = |label: &str, detail: &str| SearchChoice {
            id: label.to_owned().into(),
            label: label.to_owned().into(),
            detail: detail.to_owned().into(),
        };
        let choices = [
            choice("NPN Transistor", "Semiconductors"),
            choice("Clock", "Sources"),
        ];
        let found = |text: &str| matching(&choices, text).len();
        assert_eq!(found(""), 2);
        assert_eq!(found("npn semi"), 1);
        assert_eq!(found("clock semi"), 0);
    }

    struct TestCircuit<'a> {
        _folder: tempfile::TempDir,
        file: PathBuf,
        project: Entity<Project>,
        view: Entity<WorkbenchView<CircuitCanvas>>,
        canvas: Entity<CircuitCanvas>,
        cx: &'a mut VisualTestContext,
    }

    impl TestCircuit<'_> {
        fn wait_until(&mut self, what: &str, is_expected: impl Fn(&CircuitCanvas, &App) -> bool) {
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
                let state = canvas
                    .session(cx)
                    .map(|session| session.read(cx).state().clone());
                let design = canvas.design.read(cx);
                let error = design.error();
                let part = canvas.selected_part();
                panic!("waited in vain until {what}: {error:?} {part:?} {state:?}");
            });
        }

        fn wait_for_parts(&mut self, count: usize) {
            self.wait_until(&format!("there are {count} parts"), |canvas, cx| {
                let document = canvas.design.read(cx).document(cx);
                document.is_some_and(|document| document.item_count == count)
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

        fn take_tool(&mut self, action: impl gpui::Action, class: &str) {
            self.act(action);
            self.wait_until("the tool is taken", |canvas, _| {
                canvas.placing() == Some(class)
            });
        }

        fn on_screen(&mut self, [x, y]: [f32; 2]) -> Point<Pixels> {
            self.canvas.read_with(self.cx, |canvas, _| {
                let [a, b, c, d, e, f] = canvas.frame.as_ref().unwrap().view;
                canvas.bounds.origin + point(px(a * x + c * y + e), px(b * x + d * y + f))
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

        /// A voltage source with a resistor across it.
        fn draw_loop(&mut self) {
            self.take_tool(VoltageSource, "DCVoltageElm");
            self.drag([0., 64.], [0., 64.]);
            self.wait_for_parts(1);
            self.take_tool(Resistor, "ResistorElm");
            self.drag([0., 0.], [128., 0.]);
            self.wait_for_parts(2);
            self.take_tool(Wire, "WireElm");
            self.drag([128., 0.], [128., 64.]);
            self.wait_for_parts(3);
            self.drag([128., 64.], [0., 64.]);
            self.wait_for_parts(4);
            self.act(menu::Cancel);
            self.wait_until("the tool is put back", |canvas, _| {
                canvas.placing().is_none()
            });
        }

        fn select_resistor(&mut self) {
            self.drag([64., 0.], [64., 0.]);
            self.wait_until("the resistor is selected", |canvas, _| {
                canvas
                    .selected_part()
                    .is_some_and(|part| part.name == "Resistor")
            });
        }

        fn wait_for_reading(&mut self, reading: &str) {
            self.wait_until(&format!("the resistor shows {reading}"), |canvas, _| {
                let part = canvas.selected_part();
                part.is_some_and(|part| {
                    part.readings
                        .iter()
                        .any(|line| line.ends_with(&format!("= {reading}")))
                })
            });
        }

        async fn save(&mut self) {
            let project = self.project.clone();
            let saved = self.view.update_in(self.cx, |view, window, cx| {
                view.save(SaveOptions::default(), project, window, cx)
            });
            saved.await.unwrap();
            self.wait_until("the circuit is saved", |canvas, cx| {
                !canvas.design.read(cx).is_dirty(cx)
            });
        }
    }

    async fn open_circuit(cx: &mut TestAppContext) -> Option<TestCircuit<'_>> {
        if std::env::var_os("ZEE_CIRCUITJS").is_none() {
            eprintln!("skipped: ZEE_CIRCUITJS is not set");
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
        let file = root.join("divider.circuit");
        CircuitJs::create_design(&file).unwrap();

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
        let mut circuit = TestCircuit {
            _folder: folder,
            file,
            project,
            view,
            canvas,
            cx,
        };
        circuit.wait_until("the circuit is shown", |canvas, _| canvas.frame.is_some());
        Some(circuit)
    }

    #[gpui::test]
    async fn test_draws_runs_and_changes_a_circuit(cx: &mut TestAppContext) {
        let Some(mut circuit) = open_circuit(cx).await else {
            return;
        };
        circuit.draw_loop();
        circuit.select_resistor();
        circuit.wait_for_reading("5 mA");

        let (part, row) = circuit.canvas.read_with(circuit.cx, |canvas, _| {
            let part = canvas.selected_part().unwrap();
            let value = &part.values[0];
            assert!(value.can_slide);
            assert_eq!(value.kind, ValueKind::Text { text: "1k".into() });
            (part.index, value.row)
        });
        let field = circuit.cx.debug_bounds("part-value-0").unwrap().center();
        circuit.cx.simulate_click(field, Modifiers::default());
        circuit.cx.simulate_input("2k");
        circuit.cx.dispatch_action(menu::Confirm);
        circuit.wait_for_reading("2.5 mA");
        circuit.act(Undo);
        circuit.wait_for_reading("5 mA");

        circuit.canvas.update(circuit.cx, |canvas, cx| {
            canvas.change("add_slider", json!({ "part": part, "row": row }), cx)
        });
        circuit.wait_until("there is a slider", |canvas, _| {
            canvas.frame.as_ref().unwrap().sliders.len() == 1
        });
        circuit.cx.run_until_parked();
        // The resistor goes from 100 Ω to 10 kΩ, and the click is at the end.
        let slider = circuit.cx.debug_bounds("slider-0").unwrap();
        let end = point(slider.right() - px(1.), slider.center().y);
        circuit.cx.simulate_click(end, Modifiers::default());
        circuit.wait_for_reading("500 μA");
        circuit.act(Undo);
        circuit.wait_for_reading("5 mA");

        circuit.act(AddScope);
        circuit.wait_until("the scope has recorded", |canvas, _| {
            let scopes = &canvas.frame.as_ref().unwrap().scopes;
            scopes.first().is_some_and(|scope| {
                scope.plots.len() == 2 && scope.plots.iter().all(|plot| plot.highest != "")
            })
        });
        circuit.act(ToggleRunning);
        circuit.wait_until("the circuit is held", |canvas, _| !canvas.is_running());

        circuit.save().await;
        let text = std::fs::read_to_string(&circuit.file).unwrap();
        let kinds: Vec<_> = text
            .lines()
            .filter_map(|line| line.split(' ').next())
            .collect();
        for kind in ["v", "r", "w", "o", "38"] {
            assert!(kinds.contains(&kind), "no {kind} in {text}");
        }

        circuit.act(Delete);
        circuit.wait_for_parts(3);
        circuit.act(Undo);
        circuit.wait_for_parts(4);
        // Leaves no copy of unsaved work in the folder of the user.
        circuit.save().await;
    }

    #[gpui::test]
    async fn test_the_middle_button_moves_the_view(cx: &mut TestAppContext) {
        let Some(mut circuit) = open_circuit(cx).await else {
            return;
        };
        circuit.draw_loop();
        let before = circuit.on_screen([0., 0.]);
        let from = circuit.on_screen([64., 0.]);
        let moved = point(px(40.), px(25.));
        let (middle, none) = (MouseButton::Middle, Modifiers::default());
        circuit.cx.simulate_mouse_down(from, middle, none);
        circuit.cx.simulate_mouse_move(from + moved, middle, none);
        circuit.cx.simulate_mouse_up(from + moved, middle, none);
        circuit.wait_until("the view has moved", |canvas, _| {
            let [_, _, _, _, x, y] = canvas.frame.as_ref().unwrap().view;
            let shown = canvas.bounds.origin + point(px(x), px(y)) - before - moved;
            shown.x.abs() < px(0.1) && shown.y.abs() < px(0.1)
        });
        circuit.wait_for_parts(4);
        circuit.save().await;
    }

    #[gpui::test]
    async fn test_a_schematic_is_created_only_when_accepted(cx: &mut TestAppContext) {
        if std::env::var_os("ZEE_KELVIN").is_none() {
            eprintln!("skipped: ZEE_KELVIN is not set");
            return;
        }
        let Some(mut circuit) = open_circuit(cx).await else {
            return;
        };
        circuit.draw_loop();
        circuit.save().await;
        let before = std::fs::read_to_string(&circuit.file).unwrap();
        let folder = circuit.file.with_extension("");
        circuit.act(ApplyToSchematic);
        circuit.wait_until("the preview is shown", |canvas, _| canvas.preview.is_some());
        circuit.cx.run_until_parked();
        assert!(!folder.exists());

        let created = circuit.canvas.update(circuit.cx, |canvas, cx| {
            canvas.create_schematic_in(folder.clone(), cx)
        });
        let files = created.await.unwrap();
        let schematic = std::fs::read_to_string(&files[1]).unwrap();
        assert!(schematic.contains("Device:R") && schematic.contains("\"1k\""));
        circuit.wait_until("the preview is closed", |canvas, _| {
            canvas.preview.is_none()
        });
        assert_eq!(std::fs::read_to_string(&circuit.file).unwrap(), before);
    }

    #[gpui::test]
    async fn test_a_file_that_is_open_as_text_can_be_closed(cx: &mut TestAppContext) {
        let Some(mut circuit) = open_circuit(cx).await else {
            return;
        };
        let path = circuit.view.read_with(circuit.cx, |view, cx| {
            workspace::Item::active_project_path(view, cx).unwrap()
        });
        let opened = circuit
            .project
            .update(circuit.cx, |project, cx| project.open_buffer(path, cx));
        let buffer = opened.await.unwrap();
        let workspace = circuit
            .cx
            .update(|window, cx| Workspace::for_window(window, cx).unwrap());
        let project = circuit.project.clone();
        let view = circuit.view.clone();
        // The text is in a workbench tab that is hidden behind the circuit.
        let editor = workspace.update_in(circuit.cx, |workspace, window, cx| {
            let circuit_tab = workspace.active_pane().clone();
            workspace.open_workbench_tab(&circuit_tab, window, cx);
            let text_tab = workspace.active_pane().clone();
            workspace.choose_workbench(&text_tab, WorkbenchKind::Programming, window, cx);
            let editor = cx.new(|cx| editor::Editor::for_buffer(buffer, Some(project), window, cx));
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
            assert!(workspace.reveal_item(&view, window, cx));
            assert_eq!(workspace.active_pane(), &circuit_tab);
            editor
        });

        let press = |circuit: &mut TestCircuit, button: &'static str| {
            let is_refused = circuit.canvas.update(circuit.cx, |canvas, cx| {
                !canvas
                    .design
                    .update(cx, |design, cx| design.begin_change(cx))
            });
            assert!(is_refused);
            circuit.cx.run_until_parked();
            let button = circuit.cx.debug_bounds(button).unwrap().center();
            circuit.cx.simulate_click(button, Modifiers::default());
            circuit.cx.run_until_parked();
        };
        press(&mut circuit, "show-text-file");
        workspace.update_in(circuit.cx, |workspace, window, cx| {
            let shown = workspace.active_item(cx).unwrap();
            assert_eq!(shown.item_id(), editor.entity_id());
            assert!(workspace.reveal_item(&view, window, cx));
        });
        drop(editor);
        press(&mut circuit, "close-text-file");
        circuit.canvas.update(circuit.cx, |canvas, cx| {
            let can_edit = canvas
                .design
                .update(cx, |design, cx| design.begin_change(cx));
            assert!(can_edit);
        });
    }

    #[gpui::test]
    async fn test_scrolling_a_list_keeps_the_view(cx: &mut TestAppContext) {
        let Some(mut circuit) = open_circuit(cx).await else {
            return;
        };
        let before = circuit.on_screen([0., 0.]);
        circuit.act(PlacePart);
        circuit.wait_until("the parts are listed", |canvas, _| canvas.search.is_some());
        circuit.cx.run_until_parked();
        let list = circuit.cx.debug_bounds("search-list").unwrap();
        let below = point(list.center().x, list.bottom() + px(20.));
        for position in [list.center(), below] {
            circuit.cx.simulate_event(ScrollEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.), px(-40.))),
                ..Default::default()
            });
        }
        // Only the second one reached the circuit.
        circuit.wait_until("the view has moved", |canvas, _| {
            let [_, _, _, _, _, y] = canvas.frame.as_ref().unwrap().view;
            let moved = canvas.bounds.origin.y + px(y) - before.y;
            (moved + px(40.)).abs() < px(0.1)
        });
    }

    #[gpui::test]
    async fn test_a_new_simulator_draws_the_circuit_again(cx: &mut TestAppContext) {
        let Some(mut circuit) = open_circuit(cx).await else {
            return;
        };
        circuit.draw_loop();
        circuit.save().await;
        let session = circuit
            .canvas
            .read_with(circuit.cx, |canvas, cx| canvas.session(cx).unwrap());
        session.update(circuit.cx, |session, cx| session.restart(cx));
        circuit
            .canvas
            .update(circuit.cx, |canvas, _| canvas.frame = None);
        circuit.wait_until("the circuit is shown again", |canvas, _| {
            canvas.frame.is_some()
        });
        circuit.select_resistor();
        circuit.wait_for_reading("5 mA");
    }
}
