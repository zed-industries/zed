//! One open circuit: the simulator, its file, and what a canvas shows of it.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use circuit_core::{
    draw::TextMetrics,
    editor::{self, Editor, MouseMode},
    elm::{EditInfo, EditWidget},
    scope::{
        FLAG_SHOW_FREQ, FLAG_SHOW_I, FLAG_SHOW_MIN, FLAG_SHOW_V, Scope, ScopePlot, UNITS_A,
        UNITS_V, VAL_CURRENT, VAL_VOLTAGE,
    },
    sim::Adjustable,
    units,
};
use circuit_wasm::Session;
use serde::{Deserialize, Serialize};

use crate::catalogue;

/// How often unsaved work is copied while it changes.
const RECOVERY_INTERVAL: Duration = Duration::from_secs(2);
/// The size of a part that is placed with a click, in circuit units.
const PART_LENGTH: f64 = 64.;
const TERMINAL_LENGTH: f64 = 32.;
/// Rows after this one mean that a part does not end its list.
const MOST_ROWS: usize = 128;
/// Simulation steps for each column of a new scope.
const SCOPE_SPEED: i32 = 64;

pub type Result<T> = std::result::Result<T, String>;

pub struct Circuit {
    session: Session,
    metrics: Widths,
    path: PathBuf,
    recovery: PathBuf,
    stamp: Option<Stamp>,
    revision: u64,
    saved_revision: u64,
    /// Whether the gesture under way has changed the circuit.
    has_gesture_changed: bool,
    is_pressed: bool,
    pressed_at: Option<(i32, i32)>,
    has_recovery: bool,
    copied_revision: u64,
    copied_at: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq)]
struct Stamp {
    modified: SystemTime,
    size: u64,
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Some(Self {
            modified: metadata.modified().ok()?,
            size: metadata.len(),
        })
    }
}

/// The widths of the characters in the font that Zee draws with, which decide
/// where a part puts its labels.
#[derive(Default)]
struct Widths(BTreeMap<char, f64>);

impl TextMetrics for Widths {
    fn measure(&mut self, text: &str, size: f64, _: bool) -> f64 {
        let width = |character| self.0.get(&character).copied().unwrap_or(0.6);
        text.chars().map(width).sum::<f64>() * size
    }
}

/// What a person does with the mouse, in pixels of the canvas.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Input {
    Hover(f64, f64),
    Press(f64, f64, u32),
    Drag(f64, f64),
    Release(f64, f64),
    Pan(f64, f64),
    Zoom(f64, f64, f64),
    Fit,
}

#[derive(Deserialize)]
pub struct FrameRequest {
    /// The time since the last frame, in milliseconds.
    elapsed: f64,
    size: [f64; 2],
    #[serde(default)]
    scope_size: [i32; 2],
    #[serde(default)]
    inputs: Vec<Input>,
}

#[derive(Serialize)]
pub struct Frame {
    revision: u64,
    view: [f64; 6],
    drawing: Vec<f64>,
    texts: Vec<String>,
    is_running: bool,
    time: String,
    /// Why the simulator cannot go on.
    stopped: Option<String>,
    loose_ends: usize,
    placing: Option<String>,
    hovered: Vec<String>,
    selected: Vec<usize>,
    part: Option<Part>,
    scopes: Vec<ScopeFrame>,
    sliders: Vec<Slider>,
    options: BTreeMap<&'static str, f64>,
}

#[derive(Serialize)]
struct Part {
    index: usize,
    name: String,
    readings: Vec<String>,
    values: Vec<PartValue>,
    can_scope: bool,
}

#[derive(Serialize)]
struct PartValue {
    row: usize,
    name: String,
    #[serde(flatten)]
    kind: ValueKind,
    can_slide: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ValueKind {
    Text { text: String },
    Switch { is_on: bool },
    Choice { choices: Vec<String>, chosen: i32 },
}

#[derive(Serialize)]
struct ScopeFrame {
    title: String,
    seconds_per_column: f64,
    grid_step: f64,
    plots: Vec<Plot>,
}

#[derive(Serialize)]
struct Plot {
    unit: &'static str,
    /// A value is at `middle - factor * (value + offset)` pixels from the top.
    middle: f64,
    factor: f64,
    offset: f64,
    /// The lowest and the highest value of each column, or nothing before the
    /// recording began.
    columns: Vec<[Option<f32>; 2]>,
    highest: String,
    lowest: String,
    frequency: Option<String>,
}

#[derive(Serialize)]
struct Slider {
    title: String,
    text: String,
    /// Between 0 and 1.
    position: f64,
}

#[derive(Serialize)]
pub struct State {
    revision: u64,
    undo: usize,
    redo: usize,
    is_modified: bool,
    parts: usize,
    is_changed_on_disk: bool,
    has_recovery: bool,
}

/// A part with its connections, for a schematic.
#[derive(Serialize)]
pub struct NetlistPart {
    index: usize,
    kind: String,
    name: String,
    /// Tells variants of one kind apart, such as NPN and PNP.
    detail: String,
    start: [i32; 2],
    end: [i32; 2],
    values: Vec<NetlistValue>,
    pins: Vec<Pin>,
}

#[derive(Serialize)]
struct NetlistValue {
    name: String,
    value: f64,
    text: String,
}

#[derive(Serialize)]
struct Pin {
    position: [i32; 2],
    net: i32,
}

impl Circuit {
    pub fn open(path: PathBuf, recovery_folder: &Path) -> Result<Self> {
        let recovery = recovery_folder.join(format!("{:016x}.circuit", fingerprint(&path)));
        let mut this = Self {
            session: Session::new(),
            metrics: Widths::default(),
            has_recovery: recovery.is_file(),
            path,
            recovery,
            stamp: None,
            revision: 1,
            saved_revision: 1,
            has_gesture_changed: false,
            is_pressed: false,
            pressed_at: None,
            copied_revision: 1,
            copied_at: None,
        };
        this.read_file()?;
        Ok(this)
    }

    fn read_file(&mut self) -> Result<()> {
        let stamp = Stamp::of(&self.path);
        let text = fs::read_to_string(&self.path)
            .map_err(|error| format!("could not read {}: {error}", self.path.display()))?;
        self.load(&text)?;
        self.stamp = stamp;
        Ok(())
    }

    /// A circuit with parts that the simulator does not know would lose them
    /// when it is saved, so it is not opened.
    fn load(&mut self, text: &str) -> Result<()> {
        let mut session = Session::new();
        session.set_viewport(self.session.width, self.session.height);
        let unknown = session.load(text);
        if unknown > 0 {
            return Err(format!(
                "The simulator does not know {unknown} of the parts in this circuit."
            ));
        }
        session.set_running(self.session.running());
        self.session = session;
        self.is_pressed = false;
        self.has_gesture_changed = false;
        // Parts find out where they are when they are drawn.
        self.session.render(&mut self.metrics);
        self.session.zoom_to_fit();
        Ok(())
    }

    pub fn set_widths(&mut self, widths: BTreeMap<char, f64>) {
        self.metrics = Widths(widths);
    }

    pub fn state(&self) -> State {
        State {
            revision: self.revision,
            undo: self.session.editor.undo_stack.len(),
            redo: self.session.editor.redo_stack.len(),
            is_modified: self.is_modified(),
            parts: self.session.element_count(),
            is_changed_on_disk: self.stamp != Stamp::of(&self.path),
            has_recovery: self.has_recovery,
        }
    }

    fn is_modified(&self) -> bool {
        self.revision != self.saved_revision
    }

    pub fn save(&mut self) -> Result<()> {
        if self.stamp != Stamp::of(&self.path) {
            return Err(format!(
                "{} was changed by something else.",
                self.path.display()
            ));
        }
        write_whole(&self.path, &self.session.dump())
            .map_err(|error| format!("could not write {}: {error}", self.path.display()))?;
        self.stamp = Stamp::of(&self.path);
        self.saved_revision = self.revision;
        self.drop_copy()
    }

    pub fn reopen(&mut self, discard_changes: bool) -> Result<()> {
        if self.is_modified() && !discard_changes {
            return Err("The circuit has unsaved changes.".into());
        }
        self.read_file()?;
        self.revision += 1;
        self.saved_revision = self.revision;
        self.drop_copy()
    }

    pub fn recover(&mut self, restore: bool) -> Result<()> {
        if !self.has_recovery {
            return Err("There is no unsaved work to restore.".into());
        }
        if !restore {
            return self.drop_copy();
        }
        let text = fs::read_to_string(&self.recovery)
            .map_err(|error| format!("could not read the unsaved work: {error}"))?;
        self.load(&text)?;
        self.revision += 1;
        self.copied_revision = self.revision;
        self.has_recovery = false;
        Ok(())
    }

    fn drop_copy(&mut self) -> Result<()> {
        self.copied_revision = self.revision;
        self.has_recovery = false;
        match fs::remove_file(&self.recovery) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(format!("could not remove the unsaved work: {error}"))
            }
            _ => Ok(()),
        }
    }

    /// Copies unsaved work, so that it outlives a crash. A copy that an earlier
    /// session left stays until a person decides about it.
    pub fn keep_copy(&mut self, is_last: bool) -> Result<()> {
        let is_early = self
            .copied_at
            .is_some_and(|copied_at| copied_at.elapsed() < RECOVERY_INTERVAL);
        let is_needed = self.is_modified() && self.copied_revision != self.revision;
        if self.has_recovery || !is_needed || (is_early && !is_last) {
            return Ok(());
        }
        let copied = self
            .recovery
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| write_whole(&self.recovery, &self.session.dump()));
        self.copied_at = Some(Instant::now());
        self.copied_revision = self.revision;
        copied.map_err(|error| format!("could not copy the unsaved work: {error}"))
    }

    fn guard(&self) -> Result<()> {
        if self.has_recovery {
            return Err("Restore or discard the recovered work first.".into());
        }
        Ok(())
    }

    /// Runs a change as one step to undo. The circuit is compared as text,
    /// because its parts do not tell whether anything became different.
    fn change(&mut self, change: impl FnOnce(&mut Session) -> Result<()>) -> Result<()> {
        self.guard()?;
        let before = self.session.dump();
        let redo = self.session.editor.redo_stack.clone();
        self.session.push_undo();
        let changed = change(&mut self.session);
        if changed.is_ok() && self.session.dump() != before {
            self.session.mark_stale();
            self.revision += 1;
            return Ok(());
        }
        self.session.editor.undo_stack.pop();
        self.session.editor.redo_stack = redo;
        changed
    }

    pub fn undo(&mut self) -> Result<()> {
        self.restore("undo", Session::undo)
    }

    pub fn redo(&mut self) -> Result<()> {
        self.restore("redo", Session::redo)
    }

    /// The simulator reads the whole circuit again, which forgets what is
    /// selected. Parts keep their numbers unless some came or went.
    fn restore(&mut self, name: &str, restore: fn(&mut Session) -> bool) -> Result<()> {
        self.guard()?;
        let selected = Editor::selection(&self.session.sim);
        let count = self.session.element_count();
        if !restore(&mut self.session) {
            return Err(format!("There is nothing to {name}."));
        }
        if self.session.element_count() == count {
            self.select(&selected);
        }
        self.revision += 1;
        Ok(())
    }

    pub fn set_running(&mut self, is_running: bool) {
        self.session.set_running(is_running);
    }

    pub fn reset(&mut self) {
        self.session.reset();
        self.session.set_running(true);
    }

    /// Settings of the view and the speed. They are saved with the circuit but
    /// are not a change of it.
    pub fn set_option(&mut self, name: &str, value: f64) -> Result<()> {
        if !self.session.set_option(name, value) {
            return Err(format!("{name} cannot be {value}."));
        }
        Ok(())
    }

    /// Makes the next presses place parts of a class, or select again.
    pub fn place(&mut self, class: Option<&str>) -> Result<()> {
        self.guard()?;
        let Some(class) = class else {
            self.session.set_mouse_mode(MouseMode::Select.name());
            return Ok(());
        };
        if !self.session.start_add(class) {
            return Err(format!("The simulator has no part named {class}."));
        }
        self.session.clear_selection();
        Ok(())
    }

    pub fn select(&mut self, parts: &[usize]) {
        self.session.clear_selection();
        for &part in parts {
            self.session.select_element(part, true);
        }
    }

    pub fn select_all(&mut self) {
        self.session.select_all();
    }

    pub fn delete(&mut self) -> Result<()> {
        self.change(|session| {
            let removed = Editor::selection(&session.sim);
            Editor::delete_selected(&mut session.sim);
            // The editor moves the sliders to the new numbers of their parts,
            // but not the scopes.
            session.sim.scopes.retain_mut(|scope| {
                scope
                    .plots
                    .retain_mut(|plot| renumber(&mut plot.elm, &removed));
                if !renumber(&mut scope.elm, &removed) {
                    scope.elm = scope.plots.first().and_then(|plot| plot.elm);
                }
                if !renumber(&mut scope.y_elm, &removed) {
                    scope.y_elm = None;
                }
                !scope.plots.is_empty()
            });
            session.editor.mouse_elm = None;
            session.editor.mouse_post = None;
            session.editor.mouse_handle = None;
            Ok(())
        })
    }

    pub fn duplicate(&mut self) -> Result<()> {
        let has_undo = self.session.editor.undo_stack.len();
        self.change(|session| {
            session.duplicate();
            // The editor makes its own step, which would be a second one.
            session.editor.undo_stack.truncate(has_undo + 1);
            Ok(())
        })
    }

    pub fn set_value(&mut self, part: usize, row: usize, text: &str) -> Result<()> {
        self.change(|session| {
            let info = edit_info(session, part, row)?;
            let is_text =
                info.text_value().is_some() || matches!(info.widget, EditWidget::TextArea(..));
            let is_set = if is_text {
                session.set_edit_text(part, row, text)
            } else {
                let value = units::parse_units(text)
                    .filter(|value| value.is_finite())
                    .ok_or_else(|| format!("“{text}” is not a number."))?;
                session.set_edit_value(part, row, value)
            };
            is_set
                .then_some(())
                .ok_or_else(|| format!("{} cannot be changed.", info.name))
        })
    }

    pub fn add_scope(&mut self, part: usize) -> Result<()> {
        self.change(|session| {
            let element = session.sim.get_elm(part).ok_or("There is no such part.")?;
            let is_wire = element.is_wire();
            let mut scope = Scope::new();
            scope.elm = Some(part);
            scope.position = session.sim.scopes.len() as i32;
            scope.flags = FLAG_SHOW_V | FLAG_SHOW_MIN | FLAG_SHOW_FREQ;
            let volts = ScopePlot::with_value(Some(part), UNITS_V, VAL_VOLTAGE, 1.);
            scope.plots.push(volts);
            if !is_wire {
                scope.flags |= FLAG_SHOW_I;
                let amperes = ScopePlot::with_value(Some(part), UNITS_A, VAL_CURRENT, 1.);
                scope.plots.push(amperes);
            }
            scope.set_speed(SCOPE_SPEED, session.sim.st.t);
            session.sim.scopes.push(scope);
            Ok(())
        })
    }

    pub fn remove_scope(&mut self, index: usize) -> Result<()> {
        self.change(|session| {
            if index >= session.sim.scopes.len() {
                return Err("There is no such scope.".into());
            }
            session.sim.scopes.remove(index);
            for (position, scope) in session.sim.scopes.iter_mut().enumerate() {
                scope.position = position as i32;
            }
            Ok(())
        })
    }

    /// Shows twice or half as much time.
    pub fn scale_scope(&mut self, index: usize, is_longer: bool) -> Result<()> {
        self.change(|session| {
            let scope = session
                .sim
                .scopes
                .get(index)
                .ok_or("There is no such scope.")?;
            let speed = scope.speed;
            session.set_scope_speed(index, if is_longer { speed * 2 } else { speed / 2 });
            Ok(())
        })
    }

    /// Adds a slider from a tenth of the value to ten times of it.
    pub fn add_slider(&mut self, part: usize, row: usize) -> Result<()> {
        self.change(|session| {
            let info = edit_info(session, part, row)?;
            let is_there = session
                .sim
                .adjustables
                .iter()
                .any(|slider| slider.elm == part && slider.edit_item == row);
            if is_there {
                return Err(format!("{} has a slider already.", info.name));
            }
            if !can_slide(&info) {
                return Err(format!("{} cannot have a slider.", info.name));
            }
            let (min_value, max_value) = if info.value > 0. {
                (info.value / 10., info.value * 10.)
            } else if info.value < 0. {
                (info.value * 10., info.value / 10.)
            } else {
                (0., 10.)
            };
            session.sim.adjustables.push(Adjustable {
                elm: part,
                edit_item: row,
                min_value,
                max_value,
                slider_text: plain(&info.name),
                position: 0.,
            });
            Ok(())
        })
    }

    pub fn remove_slider(&mut self, index: usize) -> Result<()> {
        self.change(|session| {
            if index >= session.sim.adjustables.len() {
                return Err("There is no such slider.".into());
            }
            session.sim.adjustables.remove(index);
            Ok(())
        })
    }

    /// Moves a slider. All moves until the mouse is released are one step.
    pub fn slide(&mut self, index: usize, position: f64, is_first: bool) -> Result<()> {
        self.guard()?;
        let slider = self.session.sim.adjustables.get(index);
        let slider = slider.ok_or("There is no such slider.")?.clone();
        let value = slider_value(&slider, position.clamp(0., 1.));
        if is_first {
            self.session.push_undo();
        }
        if !self
            .session
            .set_edit_value(slider.elm, slider.edit_item, value)
        {
            return Err("The value cannot be changed.".into());
        }
        self.revision += 1;
        Ok(())
    }

    fn handle(&mut self, input: Input) -> Result<()> {
        match input {
            Input::Hover(x, y) => self.session.mouse_move(x, y),
            Input::Pan(x, y) => self.session.pan(x, y),
            Input::Zoom(factor, x, y) => self.session.zoom(factor, x, y),
            Input::Fit => self.session.zoom_to_fit(),
            Input::Press(x, y, modifiers) => {
                self.guard()?;
                self.is_pressed = true;
                self.has_gesture_changed = false;
                self.pressed_at = Some(self.grid_point(x, y));
                self.edit(|session| session.mouse_down(x, y, modifiers));
            }
            Input::Drag(x, y) if self.is_pressed => {
                self.edit(|session| session.mouse_drag(x, y));
            }
            Input::Release(x, y) if self.is_pressed => {
                self.is_pressed = false;
                let end = self.end_of_click(x, y).unwrap_or((x, y));
                self.edit(|session| {
                    session.mouse_drag(end.0, end.1);
                    session.mouse_up(end.0, end.1);
                });
                self.revision += u64::from(self.has_gesture_changed);
            }
            Input::Drag(..) | Input::Release(..) => {}
        }
        Ok(())
    }

    fn edit(&mut self, edit: impl FnOnce(&mut Session)) {
        let before = self.session.dump();
        edit(&mut self.session);
        self.has_gesture_changed |= self.session.dump() != before;
    }

    fn grid_point(&self, x: f64, y: f64) -> (i32, i32) {
        let [x, y] = self.session.to_circuit(x, y);
        let snap = |side| Editor::snap_grid(&self.session.sim, side as i32);
        (snap(x), snap(y))
    }

    /// Where a part ends that was placed with a click instead of a drag. A wire
    /// has no size of its own, so it needs the drag.
    fn end_of_click(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let editor = &self.session.editor;
        let class = editor.adding.as_deref()?;
        let is_click = editor.mode == MouseMode::AddElm
            && self.pressed_at == Some(self.grid_point(x, y))
            && class != "WireElm";
        let scale = self.session.view.scale();
        is_click.then(|| match class {
            "GroundElm" => (x, y + TERMINAL_LENGTH * scale),
            "RailElm" | "ACRailElm" | "SquareRailElm" | "ClockElm" => {
                (x, y - TERMINAL_LENGTH * scale)
            }
            "LabeledNodeElm" | "OutputElm" | "LogicOutputElm" => (x + TERMINAL_LENGTH * scale, y),
            "LogicInputElm" => (x - TERMINAL_LENGTH * scale, y),
            "DCVoltageElm" | "ACVoltageElm" | "CurrentElm" => (x, y - PART_LENGTH * scale),
            _ => (x + PART_LENGTH * scale, y),
        })
    }

    pub fn frame(&mut self, request: FrameRequest) -> Result<Frame> {
        let is_first = self.session.width == 0.;
        self.session.set_viewport(request.size[0], request.size[1]);
        if is_first {
            self.session.zoom_to_fit();
        }
        for input in request.inputs {
            self.handle(input)?;
        }
        let [width, height] = request.scope_size;
        for index in 0..self.session.scope_count() {
            self.session.set_scope_layout(index, 0, 0, width, height);
        }
        let start = Instant::now();
        self.session
            .run_frame(request.elapsed, &mut || start.elapsed().as_secs_f64() * 1e3);

        let drawing = self.session.render(&mut self.metrics);
        // Digits that nobody can see would double the size of the reply.
        let drawing = drawing
            .into_iter()
            .map(|number| {
                if number.is_finite() {
                    (number * 100.).round() / 100.
                } else {
                    0.
                }
            })
            .collect();
        let selected = Editor::selection(&self.session.sim);
        let editor = &self.session.editor;
        Ok(Frame {
            revision: self.revision,
            view: self.session.view(),
            drawing,
            texts: self.session.dl.texts().to_vec(),
            is_running: self.session.running(),
            time: units::get_time_text(self.session.time()),
            stopped: self.session.sim.st.stop_message.clone(),
            loose_ends: self.session.sim.bad_connection_list.len(),
            placing: editor
                .adding
                .clone()
                .filter(|_| editor.mode == MouseMode::AddElm),
            hovered: editor
                .mouse_elm
                .map(|part| editor::info_lines(&self.session.sim, Some(part), false))
                .unwrap_or_default(),
            part: match selected[..] {
                [index] => self.part(index),
                _ => None,
            },
            selected,
            scopes: (0..self.session.scope_count())
                .map(|index| self.scope(index))
                .collect(),
            sliders: self
                .session
                .sim
                .adjustables
                .iter()
                .filter_map(|slider| self.slider(slider))
                .collect(),
            options: [
                "dots",
                "volts_check",
                "show_values",
                "speed_bar",
                "current_bar",
            ]
            .map(|name| (name, self.session.option(name)))
            .into(),
        })
    }

    fn part(&self, index: usize) -> Option<Part> {
        let element = self.session.sim.get_elm(index)?;
        let values = (0..MOST_ROWS)
            .map_while(|row| Some((row, element.edit_info(row)?)))
            .filter_map(|(row, info)| {
                let can_slide = can_slide(&info);
                let text = info.text_value();
                let kind = match info.widget {
                    EditWidget::Checkbox(is_on) => ValueKind::Switch { is_on },
                    EditWidget::Choice(choices, chosen) => ValueKind::Choice { choices, chosen },
                    EditWidget::TextArea(text, _) => ValueKind::Text { text },
                    EditWidget::Text => ValueKind::Text {
                        text: text.unwrap_or_else(|| value_text(info.value)),
                    },
                    // The buttons open windows of CircuitJS1.
                    EditWidget::Button(_) => return None,
                };
                Some(PartValue {
                    row,
                    name: plain(&info.name),
                    kind,
                    can_slide,
                })
            })
            .collect();
        let mut readings = editor::info_lines(&self.session.sim, Some(index), false);
        if !readings.is_empty() {
            readings.remove(0);
        }
        Some(Part {
            index,
            name: catalogue::spaced(&element.display_name()),
            readings,
            values,
            can_scope: element.post_count() > 0,
        })
    }

    fn slider(&self, slider: &Adjustable) -> Option<Slider> {
        let info = edit_info(&self.session, slider.elm, slider.edit_item).ok()?;
        Some(Slider {
            title: slider.slider_text.clone(),
            text: value_text(info.value),
            position: slider_position(slider, info.value),
        })
    }

    fn scope(&mut self, index: usize) -> ScopeFrame {
        self.session.scope_advance_scale(index);
        let max_time_step = self.session.sim.st.max_time_step;
        let sim = &self.session.sim;
        let scope = &sim.scopes[index];
        let visible = scope.visible_plots();
        let plots = visible.iter().enumerate().filter_map(|(place, &raw)| {
            let plot = scope.plots.get(raw)?;
            let geometry = scope.grid_geometry_for(place)?;
            let unit = match plot.units {
                UNITS_V => "V",
                UNITS_A => "A",
                circuit_core::scope::UNITS_W => "W",
                _ => "Ω",
            };
            let samples = self.session.scope_plot_data(index, raw);
            let seen = |value: f64| value.is_finite().then_some(value as f32);
            let stats = scope.stats(raw, max_time_step);
            let text = |value: Option<f64>| {
                value
                    .filter(|value| value.is_finite())
                    .map(|value| units::get_unit_text(value, unit))
                    .unwrap_or_default()
            };
            Some(Plot {
                unit,
                middle: f64::from((scope.rect.height - 1) / 2),
                factor: geometry.mult,
                offset: geometry.offset,
                columns: samples
                    .chunks_exact(2)
                    .map(|column| [seen(column[0]), seen(column[1])])
                    .collect(),
                highest: text(stats.as_ref().map(|stats| stats.max)),
                lowest: text(stats.as_ref().map(|stats| stats.min)),
                frequency: stats
                    .map(|stats| stats.frequency)
                    .filter(|frequency| *frequency > 0. && frequency.is_finite())
                    .map(|frequency| units::get_unit_text(frequency, "Hz")),
            })
        });
        let title = scope.text.clone().unwrap_or_else(|| {
            let part = scope.plots.first().and_then(|plot| sim.get_elm(plot.elm?));
            part.map(|part| catalogue::spaced(&part.display_name()))
                .unwrap_or_default()
        });
        ScopeFrame {
            title,
            seconds_per_column: scope.sample_interval(max_time_step),
            grid_step: scope.grid_step_x(max_time_step),
            plots: plots.collect(),
        }
    }

    pub fn netlist(&mut self) -> Vec<NetlistPart> {
        self.session.advance_analysis();
        let elements = self.session.sim.elms.iter().enumerate();
        elements
            .map(|(index, element)| {
                let base = element.base();
                NetlistPart {
                    index,
                    kind: format!("{:?}", element.kind()),
                    name: catalogue::spaced(&element.display_name()),
                    detail: editor::info_lines(&self.session.sim, Some(index), false)
                        .into_iter()
                        .next()
                        .unwrap_or_default(),
                    start: [base.x, base.y],
                    end: [base.x2, base.y2],
                    values: (0..MOST_ROWS)
                        .map_while(|row| element.edit_info(row))
                        .map(|info| NetlistValue {
                            text: info.text_value().unwrap_or_else(|| value_text(info.value)),
                            name: plain(&info.name),
                            value: match info.widget {
                                EditWidget::Checkbox(is_on) => f64::from(is_on),
                                EditWidget::Choice(_, chosen) => f64::from(chosen),
                                _ if info.value.is_finite() => info.value,
                                _ => 0.,
                            },
                        })
                        .collect(),
                    pins: (0..element.post_count())
                        .map(|pin| {
                            let position = element.post(pin);
                            Pin {
                                position: [position.x, position.y],
                                net: base.nodes.get(pin).copied().unwrap_or(-1),
                            }
                        })
                        .collect(),
                }
            })
            .collect()
    }
}

/// Moves a reference to the number that its part has after others were removed.
/// Returns whether the part is still there.
fn renumber(part: &mut Option<usize>, removed: &[usize]) -> bool {
    let Some(number) = part else {
        return true;
    };
    if removed.contains(number) {
        return false;
    }
    *number -= removed.iter().filter(|gone| **gone < *number).count();
    true
}

fn edit_info(session: &Session, part: usize, row: usize) -> Result<EditInfo> {
    let element = session.sim.get_elm(part).ok_or("There is no such part.")?;
    Ok(element
        .edit_info(row)
        .ok_or("The part has no such value.")?)
}

fn can_slide(info: &EditInfo) -> bool {
    matches!(info.widget, EditWidget::Text)
        && info.text_value().is_none()
        && !info.no_sliders
        && !info.dimensionless
}

/// A value with a prefix for its size, which can be typed again.
fn value_text(value: f64) -> String {
    units::get_short_unit_text(value, "").trim().to_owned()
}

/// Names of values can have markup for the window of CircuitJS1.
fn plain(name: &str) -> String {
    let mut text = String::new();
    let mut is_markup = false;
    for character in name.chars() {
        match character {
            '<' => is_markup = true,
            '>' if is_markup => is_markup = false,
            _ if !is_markup => text.push(character),
            _ => {}
        }
    }
    text.trim().to_owned()
}

/// Sliders over more than a decade move in even ratios, so that small values
/// can be set as well as large ones.
fn is_wide(slider: &Adjustable) -> bool {
    slider.min_value > 0. && slider.max_value >= slider.min_value * 10.
}

fn slider_value(slider: &Adjustable, position: f64) -> f64 {
    if is_wide(slider) {
        let value = slider.min_value * (slider.max_value / slider.min_value).powf(position);
        // Three digits, as a person would choose.
        let digit = 10f64.powf(value.log10().floor() - 2.);
        return (value / digit).round() * digit;
    }
    slider.value_from_position(position)
}

fn slider_position(slider: &Adjustable, value: f64) -> f64 {
    let position = if is_wide(slider) {
        (value.max(slider.min_value) / slider.min_value).ln()
            / (slider.max_value / slider.min_value).ln()
    } else {
        (value - slider.min_value) / (slider.max_value - slider.min_value)
    };
    if position.is_finite() {
        position.clamp(0., 1.)
    } else {
        0.
    }
}

/// Replaces a file at once, so that a crash cannot leave half of it.
fn write_whole(path: &Path, text: &str) -> io::Result<()> {
    let mut partial = path.as_os_str().to_owned();
    partial.push(".partial");
    fs::write(&partial, text)?;
    fs::rename(&partial, path)
}

/// FNV-1a. The hashes of the standard library can differ between versions,
/// after which unsaved work would not be found.
fn fingerprint(path: &Path) -> u64 {
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        })
}
