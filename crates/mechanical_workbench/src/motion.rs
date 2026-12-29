//! Motion studies: joints that move over time. The engine keeps the studies
//! and works out where the components are. Zee plays them on the canvas,
//! without changing the design.

use std::{collections::HashMap, rc::Rc, time::Duration};

use anyhow::Result;
use engineering_engine::EngineSession;
use engineering_workbench::{
    Axis, Chart, ChartCursor, ChartEvent, ChartLine, ChartMark, FieldEditor, Shape, SliderMove,
    Tone,
    camera::{Placement, Segment, Vector},
    editable_value, render_chart, slider,
};
use gpui::{AsyncApp, Entity, Task, WeakEntity, Window};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use ui::{Checkbox, ContextMenu, Divider, PopoverMenu, ToggleState, Tooltip, prelude::*};

use crate::{
    PartCanvas, components::ComponentList, joints::JointValue, operations::Verdict, part::Part,
    picking::PickedItem, step_inspector::row,
};

/// The engine counts steps, and Zee shows them as time.
const STEPS_PER_SECOND: f64 = 20.;
const FIRST_LENGTH: u32 = 80;
const FRAME: Duration = Duration::from_millis(16);
const CHART_HEIGHT: Pixels = px(150.);
/// The place of the length among the values that can be typed. The joints
/// come after it.
const LENGTH: usize = 0;

const EASINGS: [(&str, &str); 5] = [
    ("ease_in_out", "Smooth"),
    ("linear", "Steady"),
    ("ease_in", "Slow Start"),
    ("ease_out", "Slow End"),
    ("step", "Jump"),
];

/// The reply to SolidCraft's `motion.list` command.
#[derive(Deserialize)]
struct StudyList {
    studies: Vec<Study>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Study {
    id: u64,
    name: SharedString,
    steps: u32,
    #[serde(default)]
    keys: Vec<Keys>,
}

/// Where one value of a joint is at some of the steps.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
struct Keys {
    joint: u64,
    #[serde(default)]
    index: usize,
    #[serde(deserialize_with = "whole_steps")]
    points: Vec<(u32, f64)>,
    /// How it gets from each point to the next.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    easings: Vec<SharedString>,
    /// What Zee does not show, to send it back as it was.
    #[serde(flatten)]
    other: Map<String, Value>,
}

/// The engine sends the steps as numbers with a fraction, which is zero.
fn whole_steps<'de, D: Deserializer<'de>>(points: D) -> Result<Vec<(u32, f64)>, D::Error> {
    let points = Vec::<(f64, f64)>::deserialize(points)?;
    let points = points.into_iter();
    Ok(points
        .map(|(step, value)| (step.round() as u32, value))
        .collect())
}

/// The reply to SolidCraft's `motion.export` command.
#[derive(Default, Deserialize)]
struct Export {
    samples: Vec<Sample>,
}

#[derive(Deserialize)]
struct Sample {
    positions: Vec<Position>,
    #[serde(default)]
    stopped_by_contact: Value,
    #[serde(default)]
    stopped_by_loop: Value,
}

#[derive(Deserialize)]
struct Position {
    occurrence: String,
    pose: Pose,
}

#[derive(Clone, Copy, Deserialize)]
struct Pose {
    origin: Vector,
    x: Vector,
    y: Vector,
    z: Vector,
}

/// The reply to SolidCraft's `motion.plot` command.
#[derive(Clone, Default, Deserialize)]
struct Plot {
    time: Vec<f64>,
    joints: Vec<PlottedJoint>,
}

#[derive(Clone, Deserialize)]
struct PlottedJoint {
    joint: u64,
    #[serde(default)]
    index: usize,
    unit: SharedString,
    value: Vec<f64>,
    velocity: Vec<f64>,
    velocity_unit: SharedString,
    acceleration: Vec<f64>,
    acceleration_unit: SharedString,
}

/// The reply to SolidCraft's `motion.interference` command.
#[derive(Deserialize)]
struct Interference {
    clear: bool,
    collisions: Vec<Collision>,
}

#[derive(Clone, Deserialize)]
struct Collision {
    a: SharedString,
    b: SharedString,
    first_step: f64,
    last_step: f64,
    #[serde(default)]
    depth_mm: Option<f64>,
    /// The first and the last step of each time that they meet.
    #[serde(default)]
    steps: Vec<[f64; 2]>,
}

impl Collision {
    fn times(&self) -> Vec<[f64; 2]> {
        if self.steps.is_empty() {
            vec![[self.first_step, self.last_step]]
        } else {
            self.steps.clone()
        }
    }

    fn is_at(&self, step: f64) -> bool {
        // The engine looks at whole steps only.
        let step = step.round();
        let mut times = self.times().into_iter();
        times.any(|[first, last]| (first..=last).contains(&step))
    }
}

/// The reply to SolidCraft's `motion.trace` command.
#[derive(Deserialize)]
struct Trace {
    points: Vec<Vector>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Quantity {
    #[default]
    Position,
    Speed,
    Acceleration,
}

impl Quantity {
    const ALL: [Self; 3] = [Self::Position, Self::Speed, Self::Acceleration];

    fn title(self) -> &'static str {
        match self {
            Self::Position => "Position",
            Self::Speed => "Speed",
            Self::Acceleration => "Acceleration",
        }
    }
}

/// The reply to SolidCraft's `contact.list` command.
#[derive(Deserialize)]
struct Contacts {
    enabled: bool,
    #[serde(default)]
    sets: Vec<Value>,
}

/// The first step that a contact or a closed loop holds back.
#[derive(Clone, Debug, PartialEq)]
struct Stop {
    step: usize,
    /// The two components that touch.
    between: Option<[SharedString; 2]>,
}

/// Where the components are at every step, by their names.
#[derive(Default)]
struct Poses {
    /// Where the design has them, by the names on the way to them.
    present: HashMap<String, Placement>,
    samples: Vec<HashMap<String, Placement>>,
    stopped: Option<Stop>,
}

struct Shown {
    study: u64,
    step: f64,
    poses: Poses,
    plot: Plot,
    /// The value of a joint that the chart shows, by its place in the list.
    charted: usize,
    quantity: Quantity,
    cursor: Option<ChartCursor>,
    /// `None` before a person asked.
    collisions: Option<Interference>,
    /// What runs into what at the time that shows, as a line to read.
    collision_now: Option<Verdict>,
    trace: Vec<Vector>,
    play: Option<Task<()>>,
    is_checking: bool,
}

#[derive(Default)]
pub struct Studies {
    list: Vec<Study>,
    shown: Option<Shown>,
    repeats: bool,
    contacts: Option<Contacts>,
    typing: Option<FieldEditor>,
    _load: Option<Task<()>>,
}

struct Loaded {
    list: Vec<Study>,
    contacts: Contacts,
    poses: Poses,
    plot: Plot,
}

impl Pose {
    fn placement(self) -> Placement {
        Placement {
            columns: [self.x, self.y, self.z],
            origin: self.origin,
        }
    }
}

impl Keys {
    fn is_for(&self, value: &JointValue) -> bool {
        self.joint == value.joint && self.index == value.index
    }

    /// Changes the number of points, which some of the lists have to follow.
    fn change_points(&mut self, change: impl FnOnce(&mut Vec<(u32, f64)>)) {
        let easing = self.easing();
        change(&mut self.points);
        self.other.remove("expressions");
        self.other.remove("curves");
        self.set_easing(&easing);
    }

    fn set(&mut self, step: u32, value: f64) {
        self.change_points(
            |points| match points.binary_search_by_key(&step, |it| it.0) {
                Ok(index) => points[index].1 = value,
                Err(index) => points.insert(index, (step, value)),
            },
        );
    }

    fn easing(&self) -> SharedString {
        let first = self.easings.first().cloned();
        // The engine goes steadily where nothing else is said. What a person
        // starts here is smooth.
        let unsaid = if self.points.len() > 1 {
            "linear"
        } else {
            EASINGS[0].0
        };
        first.unwrap_or_else(|| unsaid.into())
    }

    fn set_easing(&mut self, easing: &SharedString) {
        self.easings = vec![easing.clone(); self.points.len().saturating_sub(1)];
    }
}

impl Study {
    fn seconds(&self) -> f64 {
        f64::from(self.steps) / STEPS_PER_SECOND
    }

    fn keys_of(&self, value: &JointValue) -> Option<&Keys> {
        self.keys.iter().find(|keys| keys.is_for(value))
    }

    fn set(&mut self, joint: &JointValue, step: u32, value: f64) {
        if let Some(keys) = self.keys.iter_mut().find(|keys| keys.is_for(joint)) {
            keys.set(step, value);
            return;
        }
        let mut keys = Keys {
            joint: joint.joint,
            index: joint.index,
            ..Keys::default()
        };
        // One point alone would hold the joint there from the start.
        keys.set(0, joint.value);
        keys.set(step, value);
        self.keys.push(keys);
    }

    fn remove(&mut self, joint: &JointValue, step: u32) {
        for keys in self.keys.iter_mut().filter(|keys| keys.is_for(joint)) {
            keys.change_points(|points| points.retain(|point| point.0 != step));
        }
        self.keys.retain(|keys| !keys.points.is_empty());
    }

    /// Makes everything faster or slower to fill another length.
    fn stretch(&mut self, steps: u32) {
        let steps = steps.max(1);
        let factor = f64::from(steps) / f64::from(self.steps.max(1));
        for keys in &mut self.keys {
            keys.change_points(|points| {
                for point in points.iter_mut() {
                    point.0 = (f64::from(point.0) * factor).round() as u32;
                }
                points.dedup_by_key(|point| point.0);
            });
        }
        self.steps = steps;
    }
}

impl Poses {
    fn new(present: HashMap<String, Placement>, export: Export) -> Self {
        let is_held = |value: &Value| !matches!(value, Value::Null | Value::Bool(false));
        let stopped = export
            .samples
            .iter()
            .enumerate()
            .find_map(|(step, sample)| {
                let contact = &sample.stopped_by_contact;
                let name =
                    |side: &str| Some(SharedString::from(contact[side].as_str()?.to_owned()));
                let between = name("a").zip(name("b")).map(|(a, b)| [a, b]);
                (is_held(contact) || is_held(&sample.stopped_by_loop))
                    .then_some(Stop { step, between })
            });
        let samples = export.samples.into_iter().map(|sample| {
            let positions = sample.positions.into_iter();
            positions
                .map(|position| (position.occurrence, position.pose.placement()))
                .collect()
        });
        Self {
            present,
            samples: samples.collect(),
            stopped,
        }
    }

    /// How far a body has moved from where the design has it. `within` are the
    /// components that it is in, from the outside.
    fn moved(&self, within: &[SharedString], step: f64) -> Option<Placement> {
        let last = self.samples.len().checked_sub(1)?;
        let first = (step.max(0.) as usize).min(last);
        let share = (step - first as f64).clamp(0., 1.) as f32;
        let (from, to) = (&self.samples[first], &self.samples[(first + 1).min(last)]);
        (1..=within.len()).rev().find_map(|depth| {
            let names = &within[..depth];
            let path = names.join("/");
            // The engine gives the way only for a component that is placed more
            // than once.
            let find = |sample: &HashMap<String, Placement>| {
                let name = names.last()?;
                sample
                    .get(&path)
                    .or_else(|| sample.get(name.as_ref()))
                    .copied()
            };
            let now = find(from)?.toward(&find(to)?, share);
            Some(self.present.get(&path)?.inverse().within(&now))
        })
    }
}

impl Shown {
    fn colliding(&self) -> Vec<[SharedString; 2]> {
        let found = self.collisions.iter().flat_map(|found| &found.collisions);
        let found = found.filter(|collision| collision.is_at(self.step));
        let found = found.map(|collision| [collision.a.clone(), collision.b.clone()]);
        let stopped = self.poses.stopped.as_ref();
        let stopped = stopped.filter(|stop| self.step >= stop.step as f64);
        let touching = stopped.and_then(|stop| stop.between.clone());
        found.chain(touching).collect()
    }

    fn note_collision(&mut self) {
        let is_stopped = self.poses.stopped.is_some();
        let pair = self.colliding().into_iter().next();
        self.collision_now = pair.map(|[one, other]| Verdict {
            is_good: false,
            text: if is_stopped {
                format!("{one} touches {other} and stops there.")
            } else {
                format!("{one} runs into {other}.")
            },
        });
    }
}

impl Plot {
    fn of(&self, value: &JointValue) -> Option<&PlottedJoint> {
        let mut joints = self.joints.iter();
        joints.find(|joint| joint.joint == value.joint && joint.index == value.index)
    }

    fn chart(&self, value: &JointValue, quantity: Quantity, now: f64) -> Option<Chart> {
        let joint = self.of(value)?;
        let (values, unit) = match quantity {
            Quantity::Position => (&joint.value, &joint.unit),
            Quantity::Speed => (&joint.velocity, &joint.velocity_unit),
            Quantity::Acceleration => (&joint.acceleration, &joint.acceleration_unit),
        };
        let points: Vec<_> = self
            .time
            .iter()
            .zip(values)
            .map(|(x, y)| [*x, *y])
            .collect();
        let lowest = values.iter().copied().fold(f64::INFINITY, f64::min);
        let highest = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        if !lowest.is_finite() || !highest.is_finite() {
            return None;
        }
        let room = ((highest - lowest) * 0.08).max(0.5);
        let marked = points
            .iter()
            .find(|point| point[0] >= now)
            .or(points.last())?;
        Some(Chart {
            id: "motion".into(),
            title: value.title.clone(),
            across: Axis {
                name: "Time".into(),
                unit: "s".into(),
                lowest: 0.,
                highest: self.time.last().copied().filter(|last| *last > 0.)?,
                is_logarithmic: false,
            },
            up: Axis {
                name: quantity.title().into(),
                unit: match unit.as_ref() {
                    "deg" => "°".into(),
                    _ => unit.clone(),
                },
                lowest: lowest - room,
                highest: highest + room,
                is_logarithmic: false,
            },
            marks: vec![ChartMark {
                name: "Now".into(),
                at: *marked,
                shape: Shape::Dot,
            }],
            lines: vec![ChartLine {
                name: value.title.clone(),
                tone: Tone::Main,
                points,
            }],
            handles: Vec::new(),
            is_map: false,
            is_even: false,
        })
    }
}

async fn load(
    session: Entity<EngineSession>,
    shown: Option<u64>,
    cx: &mut AsyncApp,
) -> Result<Loaded> {
    let list = session.update(cx, |session, cx| {
        session.query_as::<StudyList>("motion.list", json!({}), cx)
    });
    let contacts = session.update(cx, |session, cx| {
        session.query_as::<Contacts>("contact.list", json!({}), cx)
    });
    let (list, contacts) = (list.await?.studies, contacts.await?);
    let study = list.iter().find(|study| Some(study.id) == shown);
    let Some(study) = study.filter(|study| !study.keys.is_empty()) else {
        return Ok(Loaded {
            list,
            contacts,
            poses: Poses::default(),
            plot: Plot::default(),
        });
    };
    let (components, export, plot) = session.update(cx, |session, cx| {
        let samples = json!({
            "study": study.id,
            "duration": study.seconds(),
            "samples": study.steps + 1,
        });
        (
            session.query_as::<ComponentList>("component.list", json!({}), cx),
            session.query_as::<Export>("motion.export", json!({ "study": study.id }), cx),
            session.query_as::<Plot>("motion.plot", samples, cx),
        )
    });
    Ok(Loaded {
        poses: Poses::new(components.await?.placements(), export.await?),
        plot: plot.await?,
        list,
        contacts,
    })
}

impl Studies {
    pub fn is_shown(&self) -> bool {
        self.shown.is_some()
    }

    pub fn is_typing(&self) -> bool {
        self.typing.is_some()
    }

    fn study(&self) -> Option<&Study> {
        let shown = self.shown.as_ref()?;
        self.list.iter().find(|study| study.id == shown.study)
    }
}

/// Marks under the time when parts run into each other.
fn collision_times(shown: &Shown, steps: f64, cx: &App) -> Option<AnyElement> {
    let found = shown.collisions.iter().flat_map(|found| &found.collisions);
    let stopped = shown.poses.stopped.as_ref();
    let stopped = stopped.map(|stop| [stop.step as f64, steps]);
    let times: Vec<_> = found.flat_map(Collision::times).chain(stopped).collect();
    if times.is_empty() {
        return None;
    }
    let marks = times.into_iter().map(|[first, last]| {
        div()
            .absolute()
            .h_full()
            .min_w(px(3.))
            .left(relative((first / steps) as f32))
            .w(relative(((last - first) / steps) as f32))
            .rounded_full()
            .bg(cx.theme().status().error)
    });
    let marks = div()
        .debug_selector(|| "collision-times".into())
        .relative()
        .w_full()
        .h(px(4.))
        .children(marks);
    Some(marks.into_any_element())
}

impl PartCanvas {
    /// Reads the studies again, after the design or one of them changed.
    pub(crate) fn load_motion(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            self.motion = Studies::default();
            return;
        };
        let asked = self.motion.shown.as_ref().map(|shown| shown.study);
        self.motion._load = Some(cx.spawn(async move |this, cx| {
            let loaded = load(session, asked, cx).await;
            let shown = this.update(cx, |this, cx| {
                match loaded {
                    Ok(loaded) => {
                        this.motion.list = loaded.list;
                        this.motion.contacts = Some(loaded.contacts);
                        let study = this.motion.study().map(|study| f64::from(study.steps));
                        match (study, &mut this.motion.shown) {
                            (Some(steps), Some(shown)) => {
                                shown.poses = loaded.poses;
                                shown.plot = loaded.plot;
                                shown.step = shown.step.min(steps);
                                // They belong to the motion as it was.
                                shown.collisions = None;
                                shown.trace.clear();
                                shown.note_collision();
                            }
                            _ => {
                                this.hide_motion(cx);
                            }
                        }
                    }
                    Err(error) => {
                        if this.hide_motion(cx) {
                            this.design
                                .update(cx, |design, cx| design.show_error(&error, cx));
                        } else {
                            log::warn!("could not read the motion studies: {error:#}");
                        }
                    }
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its motion was read: {error}");
            }
        }));
    }

    fn show_motion(&mut self, study: u64, cx: &mut Context<Self>) {
        self.motion.shown = Some(Shown {
            study,
            step: 0.,
            poses: Poses::default(),
            plot: Plot::default(),
            charted: 0,
            quantity: Quantity::default(),
            cursor: None,
            collisions: None,
            collision_now: None,
            trace: Vec::new(),
            play: None,
            is_checking: false,
        });
        self.reopen_part(cx);
        self.load_motion(cx);
    }

    /// Puts the parts back. Returns whether a motion was shown.
    pub(crate) fn hide_motion(&mut self, cx: &mut Context<Self>) -> bool {
        self.motion.typing = None;
        let was_shown = self.motion.shown.take().is_some();
        if was_shown {
            self.reopen_part(cx);
        }
        was_shown
    }

    pub(crate) fn new_study(&mut self, cx: &mut Context<Self>) {
        let is_free = |name: &String| !self.motion.list.iter().any(|study| study.name == *name);
        let mut names = (1..).map(|number| format!("Motion {number}"));
        let name = names.find(is_free).unwrap_or_default();
        let study = json!({ "name": name, "steps": FIRST_LENGTH });
        self.change_study("motion.study", study, cx);
    }

    /// Changes a study, and shows it if it is a new one.
    fn change_study(&mut self, command: &'static str, study: Value, cx: &mut Context<Self>) {
        let changed = self
            .design
            .update(cx, |design, cx| design.change(command, study, cx));
        cx.spawn(async move |this, cx| {
            let reply = changed.await;
            let shown = this.update(cx, |this, cx| {
                let study = reply.as_ref().and_then(|reply| reply["study"].as_u64());
                match study.filter(|_| !this.motion.is_shown()) {
                    Some(study) => this.show_motion(study, cx),
                    None => this.load_motion(cx),
                }
                let warning = reply.as_ref();
                let warning = warning.and_then(engineering_engine::solidcraft::warning_in);
                if let Some(warning) = warning {
                    this.design
                        .update(cx, |design, cx| design.show_notice(warning, cx));
                }
            });
            if let Err(error) = shown {
                log::debug!("the design closed while its motion changed: {error}");
            }
        })
        .detach();
    }

    fn edit_study(&mut self, edit: impl FnOnce(&mut Study), cx: &mut Context<Self>) {
        let Some(mut study) = self.motion.study().cloned() else {
            return;
        };
        edit(&mut study);
        let changed = json!({ "study": study.id, "steps": study.steps, "keys": study.keys });
        let mut known = self.motion.list.iter_mut();
        if let Some(known) = known.find(|known| known.id == study.id) {
            // The next edit can come before the engine has answered.
            *known = study;
        }
        self.change_study("motion.study", changed, cx);
        cx.notify();
    }

    fn move_to_step(&mut self, step: f64, cx: &mut Context<Self>) {
        if let Some(shown) = &mut self.motion.shown {
            shown.step = step;
            shown.play = None;
            shown.note_collision();
            cx.notify();
        }
    }

    pub(crate) fn toggle_motion(&mut self, cx: &mut Context<Self>) {
        let Some(steps) = self.motion.study().map(|study| f64::from(study.steps)) else {
            return;
        };
        let Some(shown) = &mut self.motion.shown else {
            return;
        };
        cx.notify();
        if shown.play.take().is_some() {
            return;
        }
        if shown.step >= steps {
            shown.step = 0.;
        }
        let start = shown.step;
        shown.play = Some(cx.spawn(async move |this, cx| {
            let started = cx.background_executor().now();
            loop {
                cx.background_executor().timer(FRAME).await;
                let passed = cx.background_executor().now() - started;
                let step = start + passed.as_secs_f64() * STEPS_PER_SECOND;
                let goes_on = this.update(cx, |this, cx| {
                    let repeats = this.motion.repeats;
                    let Some(shown) = &mut this.motion.shown else {
                        return false;
                    };
                    let is_over = step >= steps && !repeats;
                    shown.step = if repeats {
                        step % steps
                    } else {
                        step.min(steps)
                    };
                    if is_over {
                        shown.play = None;
                    }
                    shown.note_collision();
                    cx.notify();
                    !is_over
                });
                if !goes_on.unwrap_or(false) {
                    return;
                }
            }
        }));
    }

    fn check_motion(&mut self, cx: &mut Context<Self>) {
        let (Some(session), Some(shown)) = (self.session(cx), &mut self.motion.shown) else {
            return;
        };
        shown.is_checking = true;
        let study = shown.study;
        let found = session.update(cx, |session, cx| {
            let study = json!({ "study": study });
            session.query_as::<Interference>("motion.interference", study, cx)
        });
        self.await_motion(study, found, cx, |shown, found| {
            shown.collisions = Some(found);
            shown.note_collision();
        });
    }

    /// Where the selected point of a component goes.
    fn trace_selection(&mut self, cx: &mut Context<Self>) {
        let Some((occurrence, point)) = self.point_to_trace() else {
            return;
        };
        let (Some(session), Some(shown)) = (self.session(cx), &self.motion.shown) else {
            return;
        };
        let study = shown.study;
        let trace = session.update(cx, |session, cx| {
            let trace = json!({
                "study": study,
                "occurrence": occurrence.as_ref(),
                "point": point,
            });
            session.query_as::<Trace>("motion.trace", trace, cx)
        });
        self.await_motion(study, trace, cx, |shown, trace| shown.trace = trace.points);
    }

    fn await_motion<T: 'static>(
        &mut self,
        study: u64,
        found: Task<Result<T>>,
        cx: &mut Context<Self>,
        show: impl FnOnce(&mut Shown, T) + 'static,
    ) {
        cx.notify();
        cx.spawn(async move |this, cx| {
            let found = found.await;
            let shown = this.update(cx, |this, cx| {
                let shown = this.motion.shown.as_mut();
                let Some(shown) = shown.filter(|shown| shown.study == study) else {
                    return;
                };
                shown.is_checking = false;
                match found {
                    Ok(found) => show(shown, found),
                    Err(error) => this
                        .design
                        .update(cx, |design, cx| design.show_error(&error, cx)),
                }
                cx.notify();
            });
            if let Err(error) = shown {
                log::debug!("the design closed before its motion was checked: {error}");
            }
        })
        .detach();
    }

    fn point_to_trace(&self) -> Option<(SharedString, Vector)> {
        let PickedItem::Face { index, point, .. } = &self.tools.selection.last()?.item else {
            return None;
        };
        let part = self.part.as_ref()?;
        // The numbers of the faces are those of what a person sees, so the
        // body is found by its name.
        let seen = self.seen_part()?;
        let name = &seen.bodies.get(seen.faces.get(*index)?.body)?.name;
        let body = part.bodies.iter().find(|body| body.name == *name)?;
        Some((body.within.last()?.clone(), *point))
    }

    /// Where the bodies of a part are now, while a motion is shown.
    pub(crate) fn motion_of(&self, part: &Part) -> Vec<Placement> {
        let Some(shown) = &self.motion.shown else {
            return Vec::new();
        };
        let bodies = part.bodies.iter();
        bodies
            .map(|body| {
                let moved = shown.poses.moved(&body.within, shown.step);
                moved.unwrap_or(Placement::NONE)
            })
            .collect()
    }

    /// The bodies that run into each other at the time that shows.
    pub(crate) fn colliding_bodies(&self, part: &Part) -> Vec<usize> {
        let pairs = self.motion.shown.iter().flat_map(Shown::colliding);
        pairs
            .flatten()
            .flat_map(|name| part.body_indices_within(&name))
            .collect()
    }

    pub(crate) fn collision_outline(&self, part: &Part, placements: &[Placement]) -> Vec<Segment> {
        let pairs = self.motion.shown.iter().flat_map(Shown::colliding);
        pairs
            .flat_map(|names| {
                let [one, other] = names.map(|name| part.body_indices_within(&name));
                part.overlap(placements, [&one, &other])
            })
            .collect()
    }

    pub(crate) fn collision_now(&self) -> Option<&Verdict> {
        self.motion.shown.as_ref()?.collision_now.as_ref()
    }

    /// Lets the parts stop where they touch, or go through each other.
    fn stop_at_contact(&mut self, stops: bool, cx: &mut Context<Self>) {
        let has_sets = self
            .motion
            .contacts
            .as_ref()
            .is_some_and(|contacts| !contacts.sets.is_empty());
        let (command, parameters) = match (stops, has_sets) {
            (false, _) => ("contact.disable_all", json!({})),
            // A design from SolidCraft can say which parts matter.
            (true, true) => ("contact.enable_sets", json!({ "enabled": true })),
            (true, false) => ("contact.enable_all", json!({})),
        };
        self.change_study(command, parameters, cx);
    }

    pub(crate) fn motion_trace(&self) -> Vec<Segment> {
        let trace = self.motion.shown.as_ref().map(|shown| &shown.trace);
        let points = trace.map(|trace| trace.as_slice()).unwrap_or_default();
        points
            .array_windows()
            .map(|[start, end]| Segment {
                start: *start,
                end: *end,
            })
            .collect()
    }

    fn type_motion(
        &mut self,
        index: usize,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(shown) = &mut self.motion.shown {
            shown.play = None;
        }
        self.motion.typing = Some(FieldEditor::open(
            index,
            text,
            window,
            cx,
            Self::commit_motion,
        ));
        cx.notify();
    }

    fn commit_motion(&mut self, cx: &mut Context<Self>) {
        let Some(typing) = self.motion.typing.take() else {
            return;
        };
        cx.notify();
        let text = typing.text(cx);
        let text = text.trim().trim_end_matches(['°', 's', 'm', ' ']);
        let Some(value) = text.parse::<f64>().ok().filter(|value| value.is_finite()) else {
            return;
        };
        if typing.index == LENGTH {
            let steps = (value * STEPS_PER_SECOND).round().clamp(1., 100_000.) as u32;
            self.edit_study(|study| study.stretch(steps), cx);
            return;
        }
        let joint = self.joints.values().get(typing.index - 1).cloned();
        let step = self.motion.shown.as_ref().map(|shown| shown.step);
        if let (Some(joint), Some(step)) = (joint, step) {
            self.edit_study(|study| study.set(&joint, step.round() as u32, value), cx);
        }
    }

    fn cancel_motion_typing(&mut self, cx: &mut Context<Self>) {
        self.motion.typing = None;
        cx.notify();
    }

    fn motion_field(
        &self,
        index: usize,
        value: f64,
        unit: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let typing = self.motion.typing.as_ref();
        if let Some(typing) = typing.filter(|typing| typing.index == index) {
            return typing.render(cx, Self::commit_motion, Self::cancel_motion_typing);
        }
        let shown = (value * 100.).round() / 100.;
        let text = match unit {
            "deg" => format!("{shown}°"),
            unit => format!("{shown} {unit}"),
        };
        div()
            .debug_selector(|| format!("motion-value-{index}"))
            .w_full()
            .child(
                editable_value(
                    ("motion-value", index),
                    Label::new(text).size(LabelSize::Small),
                    cx,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.type_motion(index, shown.to_string(), window, cx)
                })),
            )
            .into_any_element()
    }

    pub(crate) fn render_motion(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let has_joints = !self.joints.values().is_empty();
        if self.active_plane().is_some() || (!has_joints && self.motion.list.is_empty()) {
            return None;
        }
        let new = Button::new("new-study", "New Study")
            .label_size(LabelSize::Small)
            .on_click(cx.listener(|this, _, _, cx| {
                this.hide_motion(cx);
                this.new_study(cx)
            }));
        let mut rows = v_flex()
            .w_full()
            .gap_1()
            .child(Divider::horizontal())
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(Label::new("Motion Studies"))
                    .child(div().debug_selector(|| "new-study".into()).child(new)),
            );
        for (place, study) in self.motion.list.iter().enumerate() {
            let id = study.id;
            let shown = self.motion.shown.as_ref().filter(|shown| shown.study == id);
            let is_shown = shown.is_some();
            let name = Button::new(("study", place), study.name.clone())
                .label_size(LabelSize::Small)
                .toggle_state(is_shown)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.hide_motion(cx) || !is_shown {
                        this.show_motion(id, cx);
                    }
                }));
            let delete = IconButton::new(("delete-study", place), IconName::Trash)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text("Delete this study"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.hide_motion(cx);
                    this.change_study("motion.delete", json!({ "study": id }), cx);
                }));
            rows = rows.child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(
                        div()
                            .debug_selector(|| format!("study-{place}"))
                            .child(name),
                    )
                    .child(delete),
            );
            if let Some(shown) = shown {
                rows = rows.child(self.render_study(study, shown, cx));
            }
        }
        Some(rows.into_any_element())
    }

    fn render_study(&self, study: &Study, shown: &Shown, cx: &mut Context<Self>) -> AnyElement {
        let note = |text: SharedString| Label::new(text).size(LabelSize::Small).color(Color::Muted);
        let steps = f64::from(study.steps.max(1));
        let is_playing = shown.play.is_some();
        let play = IconButton::new(
            "play-motion",
            if is_playing {
                IconName::DebugPause
            } else {
                IconName::PlayFilled
            },
        )
        .icon_size(IconSize::Small)
        .disabled(study.keys.is_empty())
        .tooltip(Tooltip::text(if is_playing { "Pause" } else { "Play" }))
        .on_click(cx.listener(|this, _, _, cx| this.toggle_motion(cx)));
        let this = cx.weak_entity();
        let on_move =
            move |SliderMove { position, .. }: SliderMove, _: &mut Window, cx: &mut App| {
                let step = (f64::from(position) * steps).round();
                if let Err(error) = this.update(cx, |this, cx| this.move_to_step(step, cx)) {
                    log::debug!("the design closed while its motion moved: {error}");
                }
            };
        let time = format!("{:.2} s", shown.step / STEPS_PER_SECOND);
        let transport = h_flex()
            .w_full()
            .gap_1()
            .child(div().debug_selector(|| "play-motion".into()).child(play))
            .child(
                div()
                    .debug_selector(|| "motion-time".into())
                    .flex_1()
                    .min_w_0()
                    .child(slider(
                        "motion-time",
                        (shown.step / steps) as f32,
                        on_move,
                        cx,
                    )),
            )
            .child(Label::new(time).size(LabelSize::Small));
        let repeat = Checkbox::new("repeat-motion", ToggleState::from(self.motion.repeats))
            .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                this.motion.repeats = state.selected();
                // A motion that plays knows only how it was started.
                if this
                    .motion
                    .shown
                    .as_ref()
                    .is_some_and(|it| it.play.is_some())
                {
                    this.toggle_motion(cx);
                    this.toggle_motion(cx);
                }
                cx.notify();
            }));
        let stops = self.motion.contacts.as_ref().is_some_and(|it| it.enabled);
        let stop =
            Checkbox::new("stop-at-contact", ToggleState::from(stops)).on_click(cx.listener(
                |this, state: &ToggleState, _, cx| this.stop_at_contact(state.selected(), cx),
            ));
        let stop = div()
            .debug_selector(|| "stop-at-contact".into())
            .child(stop);
        let mut rows = v_flex()
            .w_full()
            .gap_1()
            .child(transport)
            .children(collision_times(shown, steps, cx))
            .child(row(
                "Length",
                self.motion_field(LENGTH, study.seconds(), "s", cx),
                cx,
            ))
            .child(row("Repeat", repeat, cx))
            .child(row("Stop at Contact", stop, cx))
            .child(note(
                "Go to a time, then click a value to set where the joint is by then.".into(),
            ));
        for (place, joint) in self.joints.values().iter().enumerate() {
            rows = rows.child(self.render_motion_joint(place, joint, study, shown, cx));
        }
        if let Some(stopped) = &shown.poses.stopped {
            let time = stopped.step as f64 / STEPS_PER_SECOND;
            let text = match &stopped.between {
                Some([one, other]) => format!(
                    "From {time:.2} s on, {one} and {other} touch, so the parts do not reach \
                     every value."
                ),
                None => format!(
                    "From {time:.2} s on, something holds the parts back, so they do not reach \
                     every value."
                ),
            };
            rows = rows.child(
                Label::new(text)
                    .size(LabelSize::Small)
                    .color(Color::Warning),
            );
        }
        if let Some(chart) = self.render_motion_chart(shown, cx) {
            rows = rows.child(chart);
        }
        let is_empty = study.keys.is_empty();
        let button = |id: &'static str, label: &'static str| {
            Button::new(id, label)
                .label_size(LabelSize::Small)
                .style(ButtonStyle::Outlined)
                .disabled(is_empty)
        };
        let check = button(
            "check-motion",
            if shown.is_checking {
                "Checking…"
            } else {
                "Check Collisions"
            },
        )
        .disabled(is_empty || shown.is_checking)
        .on_click(cx.listener(|this, _, _, cx| this.check_motion(cx)));
        let trace = button("trace-motion", "Trace Point")
            .disabled(is_empty || self.point_to_trace().is_none())
            .tooltip(Tooltip::text(
                "Shows the path of a point. Click a face before you open the study.",
            ))
            .on_click(cx.listener(|this, _, _, cx| this.trace_selection(cx)));
        let id = study.id;
        let export = |id_text, label, command, extension: &'static str, cx: &mut Context<Self>| {
            button(id_text, label).on_click(cx.listener(move |this, _, _, cx| {
                this.export_with(command, json!({ "study": id }), extension, cx)
            }))
        };
        rows = rows.child(
            h_flex()
                .w_full()
                .flex_wrap()
                .gap_1()
                .child(div().debug_selector(|| "check-motion".into()).child(check))
                .child(div().debug_selector(|| "trace-motion".into()).child(trace))
                .child(export(
                    "export-gif",
                    "Export GIF",
                    "motion.export_animation",
                    "gif",
                    cx,
                ))
                .child(export(
                    "export-csv",
                    "Export CSV",
                    "motion.export",
                    "csv",
                    cx,
                )),
        );
        if let Some(found) = &shown.collisions {
            if found.collisions.is_empty() {
                rows = rows.child(note(if found.clear {
                    "No parts run into each other.".into()
                } else {
                    "None found, but not every step could be checked.".into()
                }));
            }
            for (place, collision) in found.collisions.iter().enumerate() {
                let step = collision.first_step;
                let times = collision.times().into_iter().map(|[first, last]| {
                    let [first, last] = [first, last].map(|step| step / STEPS_PER_SECOND);
                    format!("{first:.2}–{last:.2} s")
                });
                let times = times.collect::<Vec<_>>().join(", ");
                let text = format!("{} hits {}: {times}", collision.a, collision.b);
                let depth = collision.depth_mm.map(|depth| {
                    note(format!("They go up to {depth:.1} mm into each other.").into())
                });
                rows = rows.child(
                    Button::new(("collision", place), text)
                        .label_size(LabelSize::Small)
                        .color(Color::Error)
                        .truncate(true)
                        .on_click(cx.listener(move |this, _, _, cx| this.move_to_step(step, cx))),
                );
                rows = rows.children(depth);
            }
        }
        rows.into_any_element()
    }

    fn render_motion_joint(
        &self,
        place: usize,
        joint: &JointValue,
        study: &Study,
        shown: &Shown,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let step = shown.step.round() as u32;
        let keys = study.keys_of(joint);
        let is_key = keys.is_some_and(|keys| keys.points.iter().any(|point| point.0 == step));
        let plotted = shown.plot.of(joint);
        // The values end where a contact stops the parts.
        let value = plotted.and_then(|plotted| {
            let values = &plotted.value;
            values.get(step as usize).or(values.last())
        });
        let value = value.copied().unwrap_or(joint.value);
        let toggled = joint.clone();
        let key = IconButton::new(("motion-key", place), IconName::Circle)
            .icon_size(IconSize::XSmall)
            .icon_color(if is_key { Color::Accent } else { Color::Muted })
            .tooltip(Tooltip::text(if is_key {
                "Remove the value that is set here"
            } else {
                "Keep this value here"
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.edit_study(
                    |study| {
                        if is_key {
                            study.remove(&toggled, step)
                        } else {
                            study.set(&toggled, step, value)
                        }
                    },
                    cx,
                )
            }));
        let name = Button::new(("motion-joint", place), joint.title.clone())
            .label_size(LabelSize::Small)
            .truncate(true)
            .toggle_state(shown.charted == place && plotted.is_some())
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(shown) = &mut this.motion.shown {
                    shown.charted = place;
                    cx.notify();
                }
            }));
        let easing = keys.filter(|keys| keys.points.len() > 1);
        let easing = easing.map(|keys| self.render_easing(place, joint, keys.easing(), cx));
        v_flex()
            .w_full()
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .child(div().flex_1().min_w_0().child(name))
                    .children(easing),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .child(div().flex_1().child(self.motion_field(
                        place + 1,
                        value,
                        &joint.unit,
                        cx,
                    )))
                    .child(
                        div()
                            .debug_selector(|| format!("motion-key-{place}"))
                            .child(key),
                    ),
            )
            .into_any_element()
    }

    fn render_easing(
        &self,
        place: usize,
        joint: &JointValue,
        chosen: SharedString,
        cx: &Context<Self>,
    ) -> AnyElement {
        let known = EASINGS.iter().find(|(name, _)| *name == chosen.as_ref());
        let title = known.map_or(chosen.clone(), |(_, title)| (*title).into());
        let (this, joint) = (cx.weak_entity(), joint.clone());
        PopoverMenu::new(("motion-easing", place))
            .trigger(
                Button::new(("motion-easing-button", place), title)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
            )
            .menu(move |window, cx| {
                let (this, joint, chosen) = (this.clone(), joint.clone(), chosen.clone());
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    EASINGS.into_iter().fold(menu, |menu, (name, title)| {
                        let (this, joint) = (this.clone(), joint.clone());
                        let is_on = chosen == name;
                        menu.toggleable_entry(title, is_on, IconPosition::Start, None, {
                            move |_, cx| set_easing(&this, &joint, name, cx)
                        })
                    })
                }))
            })
            .into_any_element()
    }

    fn render_motion_chart(&self, shown: &Shown, cx: &mut Context<Self>) -> Option<AnyElement> {
        let joint = self.joints.values().get(shown.charted)?;
        let now = shown.step / STEPS_PER_SECOND;
        let chart = shown.plot.chart(joint, shown.quantity, now)?;
        let quantities = Quantity::ALL.into_iter().map(|quantity| {
            Button::new(quantity.title(), quantity.title())
                .label_size(LabelSize::Small)
                .toggle_state(quantity == shown.quantity)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(shown) = &mut this.motion.shown {
                        shown.quantity = quantity;
                        cx.notify();
                    }
                }))
        });
        let quantities = h_flex().gap_1().children(quantities.collect::<Vec<_>>());
        let this = cx.weak_entity();
        let on_event = move |event: ChartEvent, cx: &mut App| {
            let ChartEvent::Point(cursor) = event else {
                return;
            };
            let pointed = this.update(cx, |this, cx| {
                if let Some(shown) = &mut this.motion.shown
                    && shown.cursor != cursor
                {
                    shown.cursor = cursor;
                    cx.notify();
                }
            });
            if let Err(error) = pointed {
                log::debug!("the design closed while its chart was read: {error}");
            }
        };
        Some(
            v_flex()
                .w_full()
                .child(quantities)
                .child(div().w_full().h(CHART_HEIGHT).child(render_chart(
                    0,
                    Rc::new(chart),
                    shown.cursor,
                    None,
                    on_event,
                    cx,
                )))
                .into_any_element(),
        )
    }
}

fn set_easing(
    canvas: &WeakEntity<PartCanvas>,
    joint: &JointValue,
    easing: &'static str,
    cx: &mut App,
) {
    let set = canvas.update(cx, |this, cx| {
        this.edit_study(
            |study| {
                for keys in study.keys.iter_mut().filter(|keys| keys.is_for(joint)) {
                    keys.other.remove("curves");
                    keys.set_easing(&easing.into());
                }
            },
            cx,
        )
    });
    if let Err(error) = set {
        log::debug!("the design closed before the choice: {error}");
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    impl Studies {
        pub fn names(&self) -> Vec<&str> {
            self.list.iter().map(|study| study.name.as_ref()).collect()
        }

        pub fn has_poses(&self) -> bool {
            let shown = self.shown.as_ref();
            shown.is_some_and(|shown| !shown.poses.samples.is_empty())
        }

        pub fn step(&self) -> Option<f64> {
            self.shown.as_ref().map(|shown| shown.step)
        }

        pub fn is_playing(&self) -> bool {
            self.shown.as_ref().is_some_and(|it| it.play.is_some())
        }

        pub fn collisions(&self) -> Option<usize> {
            let found = self.shown.as_ref()?.collisions.as_ref()?;
            Some(found.collisions.len())
        }

        pub fn points(&self) -> Vec<(u32, f64)> {
            let study = self.study().and_then(|study| study.keys.first());
            study.map(|keys| keys.points.clone()).unwrap_or_default()
        }
    }

    fn joint(value: f64) -> JointValue {
        JointValue {
            joint: 3,
            index: 0,
            title: "Hinge".into(),
            unit: "deg".into(),
            value,
            lowest: -180.,
            highest: 180.,
        }
    }

    #[test]
    fn test_values_are_set_at_steps() {
        let mut study: Study = serde_json::from_value(json!({
            "id": 1, "name": "Motion 1", "steps": 80,
            "keys": [{ "joint": 9, "points": [[0.0, 1.0]], "joint_name": "Other" }],
        }))
        .unwrap();
        assert_eq!(study.keys[0].points, [(0, 1.)]);
        let steady = json!({ "joint": 9, "points": [[0, 1], [72, 360]] });
        let steady: Keys = serde_json::from_value(steady).unwrap();
        assert_eq!(steady.easing(), "linear");
        study.keys.clear();
        study.set(&joint(15.), 40, 90.);
        study.set(&joint(15.), 80, 0.);
        study.set(&joint(15.), 40, 60.);
        assert_eq!(study.keys[0].points, [(0, 15.), (40, 60.), (80, 0.)]);
        assert_eq!(study.keys[0].easings, ["ease_in_out", "ease_in_out"]);

        study.stretch(40);
        assert_eq!(study.keys[0].points, [(0, 15.), (20, 60.), (40, 0.)]);
        assert_eq!(study.seconds(), 2.);

        study.remove(&joint(15.), 20);
        assert_eq!(study.keys[0].easings, ["ease_in_out"]);
        study.remove(&joint(15.), 0);
        study.remove(&joint(15.), 40);
        assert!(study.keys.is_empty());
    }

    #[test]
    fn test_bodies_follow_the_innermost_component() {
        let at = |x: f32| Placement {
            origin: [x, 0., 0.],
            ..Placement::NONE
        };
        let sample = |inner: f32, second: f32| {
            HashMap::from([
                ("Sub:1".into(), at(10.)),
                ("Part:1".into(), at(inner)),
                ("Sub:2/Part:1".into(), at(second)),
            ])
        };
        let present = HashMap::from([
            ("Sub:1".into(), at(10.)),
            ("Sub:1/Part:1".into(), at(20.)),
            ("Sub:2/Part:1".into(), at(50.)),
        ]);
        let poses = Poses {
            present,
            samples: vec![sample(20., 50.), sample(30., 70.)],
            stopped: None,
        };
        let moved = |within: &[&'static str], step| {
            let within: Vec<_> = within.iter().map(|name| (*name).into()).collect();
            poses
                .moved(&within, step)
                .map(|placement| placement.origin[0])
        };
        assert_eq!(moved(&["Sub:1", "Part:1"], 0.5), Some(5.));
        assert_eq!(moved(&["Sub:2", "Part:1"], 9.), Some(20.));
        assert_eq!(moved(&["Sub:1", "Unknown:1"], 1.), Some(0.));
        assert_eq!(moved(&[], 1.), None);
    }
}
