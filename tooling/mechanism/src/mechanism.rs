//! One open mechanism: its file, its editing, and what a canvas shows of it.

use std::{
    f64::consts::{PI, TAU},
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::{
    design::{
        Cam, Design, Gears, Ground, Joint, Link, Motor, Plot, Position, Quantity, Rack, Result,
        Slider, Spring, distance,
    },
    hinge::{EXACT, Hinge, PUSHED, outside},
    mesh::{self, Track, Wheel, off_rack},
    motion::{Curve, CurvePoint, Sweep},
    simulation::{Item, RATE, Simulation, link_angles, sweep_of},
    solver::{Drive, Grip, Rules, base_of, with_lengths},
    values::{self, Row, Value},
};

/// How often unsaved work is copied while it changes.
const RECOVERY_INTERVAL: Duration = Duration::from_secs(2);
/// The simulation falls behind real time instead of taking longer for a frame.
const LONGEST_WORK: Duration = Duration::from_millis(10);
/// Steps of the simulation for each recorded value.
const STEPS_PER_SAMPLE: usize = 16;
const SAMPLE_RATE: f64 = RATE / STEPS_PER_SAMPLE as f64;
/// The time that plots and trails remember at most.
const LONGEST_MEMORY: f64 = 20.;
const PLOT_SECONDS: f64 = 2.;
/// Positions for each turn of the motor in the path of a joint.
const PATH_POSITIONS: usize = 180;
/// How often a motor turns at most until its gears are back at the start.
const MOST_TURNS: usize = 10;
/// Joints that are this close to their start, in millimetres, are back.
const RETURNED: f64 = 1e-4;
const TEETH: u32 = 24;
/// How much thinner each side of a solid tooth is, in modules, so that wheels
/// can turn.
const PLAY: f64 = 0.03;
/// The length of the link on a new wheel, as a share of its radius.
const HANDLE: f64 = 0.6;
/// The length of the rod on a new cam, in millimetres.
const ROD: f64 = 40.;
/// A roller that is farther from its cam, in millimetres, has left it.
const LIFTED: f64 = 0.05;
const MOTOR_SPEED: f64 = 60.;
/// Angles for one cycle of a motor with limits.
const CYCLE_STEPS: usize = 72;
const CURVE_PIECES: usize = 60;
/// Points of a curve that are closer than this share cannot be told apart.
const LEAST_APART: f64 = 0.02;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tool {
    /// Draws links from joint to joint.
    Link,
    /// Adds a joint to a link.
    Joint,
    /// Fixes joints to the ground, or frees them.
    Ground,
    /// Lets joints slide on the ground.
    Slider,
    Motor,
    Spring,
    /// Connects two joints with toothed wheels.
    Gears,
    /// Moves a bar with a toothed wheel.
    Rack,
    /// Lifts a joint with a cam around another one.
    Cam,
    /// Draws the paths of joints.
    Trace,
    /// Moves the links without changing them.
    Hand,
}

/// What a person does with the mouse, in millimetres.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Input {
    Hover(f64, f64),
    Press(f64, f64, bool),
    Drag(f64, f64),
    Release(f64, f64),
}

#[derive(Deserialize)]
pub struct FrameRequest {
    /// The time since the last frame, in milliseconds.
    elapsed: f64,
    /// How near the mouse has to be to something, in millimetres.
    reach: f64,
    /// Positions are rounded to this many millimetres.
    grid: f64,
    #[serde(default)]
    scope_size: [f64; 2],
    #[serde(default)]
    inputs: Vec<Input>,
}

#[derive(Serialize)]
pub struct Frame {
    revision: u64,
    is_running: bool,
    is_at_start: bool,
    time: String,
    speed: f64,
    has_gravity: bool,
    /// Why the mechanism does not move as it should.
    stopped: Option<String>,
    advice: Option<String>,
    /// The motor that needs more torque than it has.
    overload: Option<String>,
    tool: Option<Tool>,
    joints: Vec<ShownJoint>,
    links: Vec<ShownLink>,
    springs: Vec<ShownSpring>,
    wheels: Vec<ShownWheel>,
    paths: Vec<Vec<Position>>,
    /// The link, the spring, or the gears that are drawn at the moment.
    drawn: Option<[Position; 2]>,
    hovered: Option<u32>,
    selected: Vec<u32>,
    part: Option<Part>,
    scopes: Vec<ScopeFrame>,
    sliders: Vec<SliderFrame>,
}

#[derive(Serialize)]
struct ShownJoint {
    id: u32,
    name: String,
    at: Position,
    /// The angle of the line on which it slides.
    slides: Option<f64>,
    is_fixed: bool,
    /// Whether the motor at the joint turns counterclockwise.
    motor: Option<bool>,
    limits: Option<ShownLimits>,
}

/// The angles that a joint is allowed to have, in degrees.
#[derive(Serialize)]
struct ShownLimits {
    /// The direction from which they count.
    start: f64,
    lowest: f64,
    highest: f64,
    angle: f64,
}

#[derive(Serialize)]
struct ShownLink {
    id: u32,
    name: String,
    /// The places of its joints in the list of joints.
    joints: Vec<usize>,
    lengths: Vec<ShownLength>,
}

/// The distance between two joints of a link.
#[derive(Serialize)]
struct ShownLength {
    joints: [usize; 2],
    text: String,
    /// The row of the value that changes it.
    row: usize,
}

#[derive(Serialize)]
struct ShownSpring {
    id: u32,
    joints: Vec<usize>,
}

/// The edge of a toothed wheel, a cam, or a roller.
#[derive(Serialize)]
struct ShownWheel {
    id: u32,
    /// The place of the link that it turns with.
    link: Option<usize>,
    outline: Vec<Position>,
    /// Whether the material is inside of the edge.
    is_solid: bool,
}

#[derive(Serialize)]
struct Part {
    index: u32,
    name: String,
    readings: Vec<String>,
    values: Vec<Value>,
    /// What a plot can show of the item.
    quantities: Vec<QuantityChoice>,
    motion: Option<ShownMotion>,
}

/// The curve of a motor with limits, or the lift of a cam.
#[derive(Serialize)]
struct ShownMotion {
    kind: &'static str,
    points: Vec<CurvePoint>,
    /// The speed or the lift along the way, and the acceleration, as shares of
    /// the largest.
    speeds: Vec<f64>,
    accelerations: Vec<f64>,
    /// Where on the curve the motor or the cam is.
    now: Option<f64>,
    facts: Vec<String>,
}

#[derive(Serialize)]
struct QuantityChoice {
    id: Quantity,
    name: &'static str,
}

#[derive(Serialize)]
struct ScopeFrame {
    title: String,
    seconds_per_column: f64,
    grid_step: f64,
    plots: Vec<PlotFrame>,
}

#[derive(Serialize)]
struct PlotFrame {
    unit: &'static str,
    /// A value is at `middle - factor * (value + offset)` pixels from the top.
    middle: f64,
    factor: f64,
    offset: f64,
    columns: Vec<[Option<f64>; 2]>,
    highest: String,
    lowest: String,
    frequency: Option<String>,
}

#[derive(Serialize)]
struct SliderFrame {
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

/// What Zee needs to build the mechanism from solid parts.
#[derive(Serialize)]
pub struct SolidSource<'a> {
    design: &'a Design,
    /// Positions of all joints while the mechanism moves.
    poses: Vec<Vec<Position>>,
    /// The smallest and the largest place of each slider on its line, from its
    /// first position.
    travels: Vec<Option<[f64; 2]>>,
    /// The angles between which the motor turns, if there is one motor. If it
    /// goes round, they are 0 and as many whole turns as all gears need.
    motor_range: Option<[f64; 2]>,
    /// How thick each link is.
    thicknesses: Vec<f64>,
    /// How far each joint may turn from its first position, if it has limits.
    limits: Vec<Option<[f64; 2]>>,
    /// The angles of a motor with limits while it goes there and back once, in
    /// degrees from the first position and with the same time between them.
    motor_angles: Option<Vec<f64>>,
    wheels: Vec<SolidWheel>,
    cams: Vec<SolidCam>,
    racks: Vec<SolidRack>,
}

/// A wheel at its first position. The joint and the link are places in their
/// lists.
#[derive(Serialize)]
struct SolidWheel {
    joint: usize,
    link: Option<usize>,
    is_ring: bool,
    /// The gears that it belongs to.
    gears: Vec<u32>,
    outline: Vec<Position>,
}

/// A cam at its first position. Joints and links are places in their lists.
#[derive(Serialize)]
struct SolidCam {
    name: String,
    joint: usize,
    link: usize,
    follower: usize,
    roller: f64,
    outline: Vec<Position>,
}

/// A bar with teeth at its first position. Links are places in their list.
#[derive(Serialize)]
struct SolidRack {
    id: u32,
    name: String,
    /// The links with the wheel and with the bar.
    link: usize,
    bar: usize,
    /// How the bar moves when the wheel turns once.
    travel: Position,
    outline: Vec<Position>,
}

/// What a drag of the mouse does.
enum Gesture {
    Nothing,
    /// Moves joints, by their places in the list, from where they were.
    Move {
        from: Position,
        joints: Vec<(usize, Position)>,
        before: Box<Design>,
        /// The place of the joint in `joints` that lands on the grid.
        lead: usize,
    },
    /// Draws a link or a spring.
    Draw {
        from: Position,
        to: Position,
    },
    /// Moves the links by hand while time stands still.
    Hand(Grip),
    /// Pulls a link while the mechanism runs.
    Pull,
    /// Moves a joint that was just added to a link.
    Place {
        joint: usize,
        before: Box<Design>,
    },
}

pub struct Mechanism {
    design: Design,
    path: PathBuf,
    recovery: PathBuf,
    stamp: Option<Stamp>,
    undo: Vec<Design>,
    redo: Vec<Design>,
    revision: u64,
    saved_revision: u64,
    has_recovery: bool,
    copied_revision: u64,
    copied_at: Option<Instant>,

    /// Where the joints are now.
    joints: Vec<Position>,
    simulation: Option<Simulation>,
    is_running: bool,
    /// The steps since the start.
    steps: u64,
    /// The part of a step that did not fit into the last frame.
    rest: f64,
    speed: f64,
    stopped: Option<String>,
    /// The recorded values of each plot. The newest is last.
    records: Vec<Vec<f64>>,
    /// What the records are of.
    recorded: Vec<(u32, Quantity)>,
    trails: Vec<Vec<Position>>,
    /// The largest torque that each joint needed since the start, in N·m.
    torques: Vec<f64>,

    analysis: Analysis,
    tool: Option<Tool>,
    gesture: Gesture,
    hovered: Option<u32>,
    selected: Vec<u32>,
}

/// What geometry tells about a design, before anything moves.
#[derive(Default)]
struct Analysis {
    freedom: usize,
    /// Positions of the joints for one turn, if one motor moves everything.
    turn: Option<Turn>,
}

struct Turn {
    poses: Vec<Vec<Position>>,
    /// The turns of the motor after which everything is back at the start.
    turns: usize,
    /// The angles between which the motor can turn if it cannot go round.
    range: Option<[f64; 2]>,
    /// Whether the motor stops before its limits, or before a whole turn.
    is_blocked: bool,
}

impl Analysis {
    fn of(design: &Design) -> Self {
        let rules = Rules::of(design);
        let start = design.positions();
        let freedom = rules.freedom(&start, design);
        let has_one_motor = design.motors().count() == 1;
        if !has_one_motor {
            return Self {
                freedom,
                turn: None,
            };
        }
        let step = TAU / PATH_POSITIONS as f64;
        if outside(design, &start, EXACT).is_some() {
            return Self {
                freedom,
                turn: None,
            };
        }
        let mut motors = Hinge::all(design).filter(|hinge| hinge.is_driven);
        let limits = motors.find_map(|hinge| hinge.turns(design));
        // Returns how far the motor comes, in radians, and whether that is all
        // that it should.
        let sweep = |direction: f64, limit: Option<f64>| {
            let mut drive = Drive::new(design);
            let mut poses = Vec::new();
            let mut reached = 0.;
            let turns = if design.gears.is_empty() && design.racks.is_empty() {
                1
            } else {
                MOST_TURNS
            };
            let most = limit.map_or(TAU * turns as f64, |limit| limit.abs().to_radians());
            for index in 1..=PATH_POSITIONS * turns {
                let is_whole = index % PATH_POSITIONS == 1 && index > 1;
                let is_back = |pose: &Vec<Position>| {
                    let mut joints = pose.iter().zip(&start);
                    joints.all(|(now, then)| distance(*now, *then) < RETURNED)
                };
                if reached >= most || (is_whole && poses.last().is_some_and(is_back)) {
                    break;
                }
                let next = (step * index as f64).min(most);
                if !drive.turn_to(&[direction * next]) {
                    return (poses, reached, true);
                }
                reached = next;
                poses.push(drive.joints.clone());
            }
            (poses, reached, false)
        };
        let (onward, up, is_blocked_up) = sweep(1., limits.map(|[_, highest]| highest));
        // Links that are in line can move in more ways there than elsewhere.
        let freedom = onward
            .get(PATH_POSITIONS / 7)
            .map_or(freedom, |pose| freedom.min(rules.freedom(pose, design)));
        let is_whole = limits.is_none() && !is_blocked_up;
        let (back, down, is_blocked_down) = if is_whole {
            (Vec::new(), 0., false)
        } else {
            sweep(-1., limits.map(|[lowest, _]| lowest))
        };
        let turns = (up / TAU).round().max(1.) as usize;
        let range = (!is_whole).then(|| [-down.to_degrees(), up.to_degrees()]);
        let poses = back
            .into_iter()
            .rev()
            .chain(std::iter::once(start))
            .chain(onward)
            .collect();
        Self {
            freedom,
            turn: Some(Turn {
                poses,
                turns,
                range,
                is_blocked: is_blocked_up || is_blocked_down,
            }),
        }
    }

    fn advice(&self, design: &Design) -> Option<String> {
        if design.links.is_empty() {
            return None;
        }
        if design
            .joints
            .iter()
            .all(|joint| joint.ground == Ground::Free)
        {
            return Some("Nothing is fixed to the ground, so the links fall.".into());
        }
        if let Some(joint) = outside(design, &design.positions(), EXACT) {
            return Some(format!(
                "Joint {} does not start between its limits.",
                design.joints[joint].name
            ));
        }
        for cam in &design.cams {
            let sharpest = Track::of(design, cam).map(|track| track.sharpest());
            if sharpest.is_some_and(|sharpest| sharpest < cam.roller) {
                return Some(format!(
                    "{} is too sharp for its roller. Make the roller or the lift smaller, or \
                     give the lift more of the turn.",
                    cam.name
                ));
            }
        }
        let blocked = self.turn.as_ref().filter(|turn| turn.is_blocked);
        if let Some([lowest, highest]) = blocked.and_then(|turn| turn.range) {
            let is_limited = design.joints.iter().any(|joint| joint.limits.is_some());
            if let Some(rack) = design.racks.first().filter(|_| !is_limited) {
                return Some(format!(
                    "{} ends when the motor has turned to {lowest:.0}° or {highest:.0}°. Limit \
                     the angle of the motor to make it go back and forth.",
                    rack.name
                ));
            }
            if is_limited {
                return Some(format!(
                    "The motor cannot go all the way. It can turn from {lowest:.0}° to \
                     {highest:.0}° from where it starts."
                ));
            }
            return Some(format!(
                "The motor cannot go all the way round. It can turn from {lowest:.0}° to \
                 {highest:.0}°."
            ));
        }
        let motors = design.motors().count();
        match self.freedom {
            0 => Some("The links hold each other, so nothing can move.".into()),
            freedom if freedom < motors => Some("The motors work against each other.".into()),
            _ => None,
        }
    }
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

impl Mechanism {
    pub fn open(path: PathBuf, recovery_folder: &Path) -> Result<Self> {
        let recovery = recovery_folder.join(format!("{:016x}.mechanism", fingerprint(&path)));
        let mut this = Self {
            design: Design::default(),
            has_recovery: recovery.is_file(),
            path,
            recovery,
            stamp: None,
            undo: Vec::new(),
            redo: Vec::new(),
            revision: 1,
            saved_revision: 1,
            copied_revision: 1,
            copied_at: None,
            joints: Vec::new(),
            simulation: None,
            is_running: false,
            steps: 0,
            rest: 0.,
            speed: 1.,
            stopped: None,
            records: Vec::new(),
            recorded: Vec::new(),
            trails: Vec::new(),
            torques: Vec::new(),
            analysis: Analysis::default(),
            tool: None,
            gesture: Gesture::Nothing,
            hovered: None,
            selected: Vec::new(),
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

    fn load(&mut self, text: &str) -> Result<()> {
        self.design = Design::read(text)?;
        self.undo.clear();
        self.redo.clear();
        self.selected.clear();
        self.renew();
        Ok(())
    }

    pub fn state(&self) -> State {
        State {
            revision: self.revision,
            undo: self.undo.len(),
            redo: self.redo.len(),
            is_modified: self.is_modified(),
            parts: self.design.item_count(),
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
        write_whole(&self.path, &self.design.write()?)
            .map_err(|error| format!("could not write {}: {error}", self.path.display()))?;
        self.stamp = Stamp::of(&self.path);
        self.saved_revision = self.revision;
        self.drop_copy()
    }

    pub fn reopen(&mut self, discard_changes: bool) -> Result<()> {
        if self.is_modified() && !discard_changes {
            return Err("The mechanism has unsaved changes.".into());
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
        let text = self.design.write()?;
        let copied = self
            .recovery
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| write_whole(&self.recovery, &text));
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

    /// Notes a change as one step to undo, if there was any.
    fn record(&mut self, before: Design) {
        if self.design == before {
            return;
        }
        self.undo.push(before);
        self.redo.clear();
        self.revision += 1;
    }

    /// Changes the design as one step to undo. The mechanism goes on from where
    /// it is if the new links allow that.
    fn change(&mut self, change: impl FnOnce(&mut Design) -> Result<()>) -> Result<()> {
        self.guard()?;
        let before = self.design.clone();
        let changed = change(&mut self.design).and_then(|()| self.design.check());
        if let Err(error) = changed {
            self.design = before;
            return Err(error);
        }
        self.record(before);
        self.renew();
        Ok(())
    }

    pub fn undo(&mut self) -> Result<()> {
        self.guard()?;
        let design = self.undo.pop().ok_or("There is nothing to undo.")?;
        self.redo.push(std::mem::replace(&mut self.design, design));
        self.revision += 1;
        self.renew();
        Ok(())
    }

    pub fn redo(&mut self) -> Result<()> {
        self.guard()?;
        let design = self.redo.pop().ok_or("There is nothing to redo.")?;
        self.undo.push(std::mem::replace(&mut self.design, design));
        self.revision += 1;
        self.renew();
        Ok(())
    }

    /// Adapts everything that follows from the design to its new state.
    fn renew(&mut self) {
        let turned = self
            .simulation
            .as_ref()
            .and_then(|simulation| simulation.motor_angles().first().copied());
        self.analysis = Analysis::of(&self.design);
        self.gesture = Gesture::Nothing;
        self.selected.retain(|id| self.design.has(*id));
        self.hovered = None;
        self.stopped = None;
        let plots = self.design.plots.iter();
        let recorded: Vec<_> = plots.map(|plot| (plot.item, plot.quantity)).collect();
        let kept = recorded.iter().map(|plot| {
            let before = self.recorded.iter().position(|other| other == plot);
            before.map_or(Vec::new(), |index| self.records[index].clone())
        });
        self.records = kept.collect();
        self.recorded = recorded;
        self.trails = vec![Vec::new(); self.design.joints.len()];
        self.torques = vec![0.; self.design.joints.len()];
        let mut drive = Drive::new(&self.design);
        let can_follow = self.design.motors().count() == 1
            && turned.is_some_and(|turned| drive.turn_to(&[turned % TAU]))
            && outside(&self.design, &drive.joints, PUSHED).is_none();
        if can_follow {
            self.joints = drive.joints;
            self.simulation = Some(Simulation::new(&self.design, &self.joints));
        } else {
            let was_running = self.is_running;
            self.reset();
            self.is_running = was_running;
        }
    }

    pub fn reset(&mut self) {
        self.is_running = false;
        self.simulation = None;
        self.steps = 0;
        self.rest = 0.;
        self.stopped = None;
        self.joints = self.design.positions();
        self.records.iter_mut().for_each(Vec::clear);
        self.trails.iter_mut().for_each(Vec::clear);
        self.torques.fill(0.);
        if matches!(self.gesture, Gesture::Hand(_) | Gesture::Pull) {
            self.gesture = Gesture::Nothing;
        }
    }

    fn is_at_start(&self) -> bool {
        self.steps == 0 && self.joints == self.design.positions()
    }

    pub fn set_running(&mut self, is_running: bool) {
        if is_running && self.stopped.is_some() {
            self.reset();
        }
        if is_running {
            self.set_tool(None);
        }
        self.is_running = is_running;
    }

    pub fn set_speed(&mut self, speed: f64) -> Result<()> {
        if !speed.is_finite() || speed <= 0. || speed > 10. {
            return Err(format!("The speed cannot be {speed}."));
        }
        self.speed = speed;
        Ok(())
    }

    pub fn set_gravity(&mut self, is_on: bool) -> Result<()> {
        self.change(|design| {
            design.has_gravity = is_on;
            Ok(())
        })
    }

    /// Takes a tool. All but the hand work on the first positions.
    pub fn set_tool(&mut self, tool: Option<Tool>) {
        if tool.is_some_and(|tool| tool != Tool::Hand) && !self.is_at_start() {
            self.reset();
        }
        if tool == Some(Tool::Hand) {
            self.is_running = false;
        }
        self.gesture = Gesture::Nothing;
        self.tool = tool;
    }

    pub fn select(&mut self, items: &[u32]) {
        self.selected = items.to_vec();
        self.selected.retain(|id| self.design.has(*id));
    }

    pub fn select_all(&mut self) {
        let design = &self.design;
        let links = design.links.iter().map(|link| link.id);
        let springs = design.springs.iter().map(|spring| spring.id);
        let joints = design.joints.iter().map(|joint| joint.id);
        let gears = design.gears.iter().map(|gears| gears.id);
        let cams = design.cams.iter().map(|cam| cam.id);
        let racks = design.racks.iter().map(|rack| rack.id);
        let items = links.chain(springs).chain(gears).chain(cams).chain(racks);
        self.selected = items.chain(joints).collect();
    }

    pub fn delete(&mut self) -> Result<()> {
        let selected = self.selected.clone();
        self.change(|design| {
            design.remove(&selected);
            Ok(())
        })
    }

    pub fn set_value(&mut self, item: u32, row: usize, text: &str) -> Result<()> {
        self.change(|design| values::set(design, item, row, text))
    }

    pub fn add_slider(&mut self, item: u32, row: usize) -> Result<()> {
        self.change(|design| {
            let value = values::number(design, item, row).ok_or("The value has no slider.")?;
            let is_there = |slider: &Slider| slider.item == item && slider.row == row;
            if design.sliders.iter().any(is_there) {
                return Err("The value has a slider already.".into());
            }
            let [lowest, highest] = values::range(row, value);
            design.sliders.push(Slider {
                item,
                row,
                lowest,
                highest,
            });
            Ok(())
        })
    }

    pub fn remove_slider(&mut self, index: usize) -> Result<()> {
        self.change(|design| {
            if index >= design.sliders.len() {
                return Err("There is no such slider.".into());
            }
            design.sliders.remove(index);
            Ok(())
        })
    }

    /// Moves a slider. A drag of it is one step to undo.
    pub fn slide(&mut self, index: usize, position: f64, is_first: bool) -> Result<()> {
        let slider = self
            .design
            .sliders
            .get(index)
            .cloned()
            .ok_or("There is no such slider.")?;
        let value = slider.lowest + (slider.highest - slider.lowest) * position.clamp(0., 1.);
        let undo = self.undo.len();
        let text = values::rounded(value);
        self.change(|design| values::set(design, slider.item, slider.row, &text))?;
        if !is_first && undo > 0 && self.undo.len() > undo {
            self.undo.pop();
        }
        Ok(())
    }

    pub fn add_scope(&mut self, item: u32, quantity: Quantity) -> Result<()> {
        if !self.quantities(item).contains(&quantity) {
            return Err(format!(
                "The item has no {}.",
                quantity.name().to_lowercase()
            ));
        }
        self.change(|design| {
            design.plots.push(Plot {
                item,
                quantity,
                seconds: PLOT_SECONDS,
            });
            Ok(())
        })
    }

    pub fn remove_scope(&mut self, index: usize) -> Result<()> {
        if index >= self.design.plots.len() {
            return Err("There is no such plot.".into());
        }
        self.change(|design| {
            design.plots.remove(index);
            Ok(())
        })
    }

    pub fn scale_scope(&mut self, index: usize, is_longer: bool) -> Result<()> {
        self.change(|design| {
            let plot = design
                .plots
                .get_mut(index)
                .ok_or("There is no such plot.")?;
            let factor = if is_longer { 2. } else { 0.5 };
            plot.seconds = (plot.seconds * factor).clamp(0.05, LONGEST_MEMORY);
            Ok(())
        })
    }

    fn quantities(&self, item: u32) -> Vec<Quantity> {
        use Quantity::*;
        match Item::of(&self.design, item) {
            Some(Item::Joint(joint)) => {
                let has_motor = self.design.joints[joint].motor.is_some();
                let mut quantities = vec![X, Y, Speed, Acceleration, Force];
                quantities.extend(has_motor.then_some(Torque));
                quantities
            }
            Some(Item::Link(_)) => vec![Angle, AngularSpeed],
            Some(Item::Spring(_)) => vec![Force, Length],
            Some(Item::Gears(_) | Item::Cam(_) | Item::Rack(_)) => vec![Force],
            None => Vec::new(),
        }
    }

    pub fn solid_source(&self) -> SolidSource<'_> {
        let poses = match &self.analysis.turn {
            Some(turn) => turn.poses.clone(),
            None => vec![self.design.positions()],
        };
        let travels = self
            .design
            .joints
            .iter()
            .enumerate()
            .map(|(index, joint)| {
                let Ground::Slider { angle } = joint.ground else {
                    return None;
                };
                let (sine, cosine) = angle.to_radians().sin_cos();
                let places = poses.iter().map(|pose| {
                    let at = pose[index];
                    (at[0] - joint.at[0]) * cosine + (at[1] - joint.at[1]) * sine
                });
                let lowest = places.clone().fold(0., f64::min);
                Some([lowest, places.fold(0., f64::max)])
            })
            .collect();
        SolidSource {
            design: &self.design,
            poses,
            travels,
            motor_range: self
                .analysis
                .turn
                .as_ref()
                .map(|turn| turn.range.unwrap_or([0., 360. * turn.turns as f64])),
            motor_angles: self.motor_cycle(),
            limits: (0..self.design.joints.len())
                .map(|joint| Hinge::of(&self.design, joint)?.turns(&self.design))
                .collect(),
            thicknesses: self.design.links.iter().map(Link::thickness).collect(),
            wheels: self.solid_wheels(),
            cams: self.solid_cams(),
            racks: self.solid_racks(),
        }
    }

    fn solid_racks(&self) -> Vec<SolidRack> {
        let start = self.design.positions();
        let (_, racks) = mesh::all_teeth(&self.design);
        let solid = racks.into_iter().filter_map(|teeth| {
            let rack = self.design.rack(teeth.rack)?;
            Some(SolidRack {
                id: rack.id,
                name: rack.name.clone(),
                link: teeth.bar.links[0],
                bar: teeth.bar.links[1],
                travel: teeth.bar.travel(&start),
                outline: teeth.outline(&start, PLAY),
            })
        });
        solid.collect()
    }

    fn solid_wheels(&self) -> Vec<SolidWheel> {
        let wheels = mesh::wheels(&self.design).into_iter();
        let solid = wheels.map(|wheel| SolidWheel {
            joint: wheel.joint,
            link: wheel.link,
            is_ring: wheel.is_ring,
            outline: wheel.outline(self.design.joints[wheel.joint].at, 0., PLAY),
            gears: wheel.gears,
        });
        solid.collect()
    }

    fn solid_cams(&self) -> Vec<SolidCam> {
        let cams = self.design.cams.iter().filter_map(|cam| {
            let track = Track::of(&self.design, cam)?;
            let center = self.design.joints[track.center].at;
            Some(SolidCam {
                name: cam.name.clone(),
                joint: track.center,
                link: track.link,
                follower: track.follower,
                roller: cam.roller,
                outline: track.outline(center, 0., cam.roller),
            })
        });
        cams.collect()
    }

    /// The edges of all wheels, cams, and rollers where they are now.
    fn shown_wheels(&self) -> Vec<ShownWheel> {
        let turns = link_angles(&self.design, &self.joints);
        let mut shown = Vec::new();
        let (wheels, racks) = mesh::all_teeth(&self.design);
        for rack in racks {
            shown.push(ShownWheel {
                id: rack.rack,
                link: Some(rack.bar.links[1]),
                outline: rack.outline(&self.joints, 0.),
                is_solid: true,
            });
        }
        for wheel in wheels {
            let center = self.joints[wheel.joint];
            let turn = wheel.link.map_or(0., |link| turns[link]);
            let mut show = |outline, is_solid| {
                shown.push(ShownWheel {
                    id: wheel.gears[0],
                    link: wheel.link,
                    outline,
                    is_solid,
                });
            };
            show(wheel.outline(center, turn, 0.), !wheel.is_ring);
            if wheel.is_ring {
                show(mesh::circle(center, wheel.rim()), false);
            }
        }
        for cam in &self.design.cams {
            let Some(track) = Track::of(&self.design, cam) else {
                continue;
            };
            let edge = track.outline(self.joints[track.center], turns[track.link], cam.roller);
            let roller = mesh::circle(self.joints[track.follower], cam.roller);
            for (link, outline) in [(Some(track.link), edge), (None, roller)] {
                shown.push(ShownWheel {
                    id: cam.id,
                    link,
                    outline,
                    is_solid: true,
                });
            }
        }
        shown
    }

    /// The gears or the cam at a position, with the link that turns there.
    fn wheel_at(&self, at: Position, reach: f64) -> Option<(u32, Option<usize>)> {
        let shown = self.shown_wheels();
        let sides = |outline: &[Position]| {
            let next = outline.iter().skip(1).chain(outline.first());
            let sides = outline.iter().zip(next).map(|(one, other)| [*one, *other]);
            sides.collect::<Vec<_>>()
        };
        let found = shown.iter().find(|wheel| {
            let sides = sides(&wheel.outline);
            sides.iter().any(|side| from_side(at, *side) <= reach)
                || (wheel.is_solid && is_inside(at, sides.into_iter()))
        })?;
        Some((found.id, found.link))
    }

    pub fn frame(&mut self, request: FrameRequest) -> Result<Frame> {
        for input in &request.inputs {
            self.handle(*input, &request)?;
        }
        if self.is_running && self.stopped.is_none() {
            self.advance(request.elapsed / 1000. * self.speed);
        }
        Ok(self.shown(&request))
    }

    fn advance(&mut self, seconds: f64) {
        if self.design.links.is_empty() {
            return;
        }
        let started = Instant::now();
        if self.simulation.is_none()
            && let Some(joint) = outside(&self.design, &self.joints, PUSHED)
        {
            self.is_running = false;
            self.stopped = Some(format!(
                "Joint {} is not between its limits. Change them or the links first.",
                self.design.joints[joint].name
            ));
            return;
        }
        let simulation = self
            .simulation
            .get_or_insert_with(|| Simulation::new(&self.design, &self.joints));
        let wanted = seconds * RATE + self.rest;
        let steps = wanted.max(0.) as usize;
        self.rest = wanted - steps as f64;
        for step in 0..steps {
            let holds = simulation.step();
            // A stiff limit pulls the links apart before it gives way.
            let forced = if !holds {
                simulation.joint_past_limits(-PUSHED)
            } else if step % STEPS_PER_SAMPLE == 0 {
                simulation.joint_past_limits(PUSHED)
            } else {
                None
            };
            if let Some(joint) = forced {
                self.is_running = false;
                self.stopped = Some(format!(
                    "Joint {} is at its limit, so the links cannot go on. Reset to start again.",
                    self.design.joints[joint].name
                ));
                break;
            }
            if step % STEPS_PER_SAMPLE == 0
                && let Some(rack) = off_rack(&self.design, &simulation.positions())
            {
                self.is_running = false;
                self.stopped = Some(format!(
                    "The wheel is at the end of {}. Reset to start again.",
                    self.design.racks[rack].name
                ));
                break;
            }
            if !holds {
                self.is_running = false;
                self.stopped = Some(match simulation.motor_angles().first() {
                    Some(angle) => format!(
                        "The links lock when the motor has turned by {:.0}°. Reset to start again.",
                        angle.to_degrees() % 360.
                    ),
                    None => "The links came apart. Reset to start again.".into(),
                });
                break;
            }
            self.steps += 1;
            if self.steps.is_multiple_of(STEPS_PER_SAMPLE as u64) {
                for (plot, record) in self.design.plots.iter().zip(&mut self.records) {
                    let value = Item::of(&self.design, plot.item)
                        .and_then(|item| simulation.measure(item, plot.quantity));
                    record.push(value.unwrap_or(0.));
                }
                for (joint, _) in self.design.motors() {
                    let torque = simulation.measure(Item::Joint(joint), Quantity::Torque);
                    let most = &mut self.torques[joint];
                    *most = most.max(torque.unwrap_or(0.).abs());
                }
                // Four positions for each frame are enough for a smooth trail.
                if self.steps.is_multiple_of(4 * STEPS_PER_SAMPLE as u64) {
                    let joints = simulation.positions();
                    for (index, joint) in self.design.joints.iter().enumerate() {
                        if joint.is_traced {
                            self.trails[index].push(joints[index]);
                        }
                    }
                }
            }
            if step % 256 == 255 && started.elapsed() > LONGEST_WORK {
                self.rest = 0.;
                break;
            }
        }
        self.joints = simulation.positions();
        let most = (LONGEST_MEMORY * SAMPLE_RATE) as usize;
        for record in &mut self.records {
            trim(record, most);
        }
        for trail in &mut self.trails {
            trim(trail, most / 4);
        }
    }

    fn handle(&mut self, input: Input, request: &FrameRequest) -> Result<()> {
        match input {
            Input::Hover(x, y) => {
                self.hovered = self.item_at([x, y], request.reach);
                Ok(())
            }
            Input::Press(x, y, adds) => self.press([x, y], adds, request),
            Input::Drag(x, y) => {
                self.drag([x, y], request);
                Ok(())
            }
            Input::Release(x, y) => {
                self.drag([x, y], request);
                self.release(request)
            }
        }
    }

    fn joint_at(&self, at: Position, reach: f64) -> Option<usize> {
        (0..self.joints.len())
            .map(|index| (index, distance(self.joints[index], at)))
            .filter(|(_, far)| *far <= reach)
            .min_by(|one, other| one.1.total_cmp(&other.1))
            .map(|(index, _)| index)
    }

    fn link_at(&self, at: Position, reach: f64) -> Option<usize> {
        self.design.links.iter().position(|link| {
            let corners: Vec<_> = self
                .design
                .indices(&link.joints)
                .into_iter()
                .map(|joint| self.joints[joint])
                .collect();
            let sides = (0..corners.len())
                .map(|index| [corners[index], corners[(index + 1) % corners.len()]]);
            sides.clone().any(|side| from_side(at, side) <= reach) || is_inside(at, sides)
        })
    }

    fn item_at(&self, at: Position, reach: f64) -> Option<u32> {
        if let Some(joint) = self.joint_at(at, reach) {
            return Some(self.design.joints[joint].id);
        }
        let spring = self.design.springs.iter().find(|spring| {
            let ends = self.design.indices(&spring.joints);
            let side = [ends[0], ends[1]].map(|joint| self.joints[joint]);
            from_side(at, side) <= reach
        });
        let link = || Some(self.design.links[self.link_at(at, reach)?].id);
        let wheel = || Some(self.wheel_at(at, reach)?.0);
        spring.map(|spring| spring.id).or_else(link).or_else(wheel)
    }

    /// The joint near a position, or else the position on the grid.
    fn snapped(&self, at: Position, request: &FrameRequest) -> Position {
        match self.joint_at(at, request.reach) {
            Some(joint) => self.joints[joint],
            None => on_grid(at, request.grid),
        }
    }

    fn press(&mut self, at: Position, adds: bool, request: &FrameRequest) -> Result<()> {
        self.guard()?;
        self.gesture = Gesture::Nothing;
        let joint = self.joint_at(at, request.reach);
        match self.tool {
            None => {
                self.press_item(at, adds, request);
                Ok(())
            }
            Some(Tool::Hand) => {
                self.take_by_hand(at, request);
                Ok(())
            }
            Some(Tool::Link | Tool::Spring | Tool::Gears | Tool::Rack | Tool::Cam) => {
                let from = self.snapped(at, request);
                self.gesture = Gesture::Draw { from, to: from };
                Ok(())
            }
            Some(Tool::Joint) => {
                let Some(link) = self.link_at(at, request.reach) else {
                    return Ok(());
                };
                let before = Box::new(self.design.clone());
                let id = add_joint(&mut self.design, on_grid(at, request.grid));
                self.design.links[link].joints.push(id);
                self.joints = self.design.positions();
                self.selected = vec![id];
                let joint = self.design.joints.len() - 1;
                self.gesture = Gesture::Place { joint, before };
                Ok(())
            }
            Some(Tool::Ground) => match joint {
                Some(joint) => self.change(|design| {
                    let joint = &mut design.joints[joint];
                    joint.ground = match joint.ground {
                        Ground::Fixed => Ground::Free,
                        Ground::Free | Ground::Slider { .. } => Ground::Fixed,
                    };
                    design.drop_loose();
                    Ok(())
                }),
                None => {
                    let at = on_grid(at, request.grid);
                    self.change(|design| {
                        let id = add_joint(design, at);
                        if let Some(joint) = design.joint_mut(id) {
                            joint.ground = Ground::Fixed;
                        }
                        Ok(())
                    })
                }
            },
            Some(Tool::Slider) => match joint {
                Some(joint) => self.change(|design| {
                    let joint = &mut design.joints[joint];
                    joint.ground = match joint.ground {
                        Ground::Slider { .. } => Ground::Free,
                        Ground::Free | Ground::Fixed => Ground::Slider { angle: 0. },
                    };
                    design.drop_loose();
                    Ok(())
                }),
                None => Ok(()),
            },
            Some(Tool::Motor) => match joint {
                Some(joint) => self.change(|design| toggle_motor(design, joint)),
                None => Ok(()),
            },
            Some(Tool::Trace) => match joint {
                Some(joint) => self.change(|design| {
                    let joint = &mut design.joints[joint];
                    joint.is_traced = !joint.is_traced;
                    Ok(())
                }),
                None => Ok(()),
            },
        }
    }

    fn press_item(&mut self, at: Position, adds: bool, request: &FrameRequest) {
        let item = self.item_at(at, request.reach);
        match item {
            Some(id) if adds => match self.selected.iter().position(|other| *other == id) {
                Some(index) => {
                    self.selected.remove(index);
                    return;
                }
                None => self.selected.push(id),
            },
            Some(id) if !self.selected.contains(&id) => self.selected = vec![id],
            Some(_) => {}
            None if adds => return,
            None => self.selected.clear(),
        }
        if item.is_none() {
            return;
        }
        if !self.is_at_start() || self.is_running {
            self.take_by_hand(at, request);
            return;
        }
        // Links and springs move with their joints. Gears and cams follow them.
        let mut moved: Vec<usize> = Vec::new();
        for id in &self.selected {
            let joints = match Item::of(&self.design, *id) {
                Some(Item::Joint(joint)) => vec![joint],
                Some(Item::Link(link)) => self.design.indices(&self.design.links[link].joints),
                Some(Item::Spring(spring)) => {
                    self.design.indices(&self.design.springs[spring].joints)
                }
                Some(Item::Gears(_) | Item::Cam(_) | Item::Rack(_)) | None => Vec::new(),
            };
            for joint in joints {
                if !moved.contains(&joint) {
                    moved.push(joint);
                }
            }
        }
        if moved.is_empty() {
            return;
        }
        let pressed = self.joint_at(at, request.reach);
        let lead = moved
            .iter()
            .position(|joint| Some(*joint) == pressed)
            .unwrap_or(0);
        self.gesture = Gesture::Move {
            from: at,
            joints: moved
                .into_iter()
                .map(|joint| (joint, self.joints[joint]))
                .collect(),
            before: Box::new(self.design.clone()),
            lead,
        };
    }

    fn take_by_hand(&mut self, at: Position, request: &FrameRequest) {
        let pressed = self.joint_at(at, request.reach);
        let of_joint = |joint: usize| {
            let id = self.design.joints[joint].id;
            let link = |link: &Link| link.joints.contains(&id);
            self.design.links.iter().position(link)
        };
        let link = pressed
            .and_then(of_joint)
            .or_else(|| self.link_at(at, request.reach))
            .or_else(|| self.wheel_at(at, request.reach)?.1);
        let Some(link) = link else {
            return;
        };
        let at = pressed.map_or(at, |joint| self.joints[joint]);
        if self.is_running {
            if let Some(simulation) = &mut self.simulation {
                simulation.hold(link, at);
                self.gesture = Gesture::Pull;
            }
            return;
        }
        let members = self.design.indices(&self.design.links[link].joints);
        if let Some(base) = base_of(&members, &self.design.positions()) {
            self.gesture = Gesture::Hand(Grip::new(base, at, &self.joints));
        }
    }

    fn drag(&mut self, at: Position, request: &FrameRequest) {
        let snapped = self.snapped(at, request);
        match &mut self.gesture {
            Gesture::Nothing => {}
            Gesture::Move {
                from, joints, lead, ..
            } => {
                let (_, start) = joints[*lead];
                let moved = [0, 1].map(|axis| start[axis] + at[axis] - from[axis]);
                // A click that shakes a little moves nothing.
                let is_click = distance(at, *from) < request.reach / 4.;
                let to = if is_click {
                    start
                } else {
                    on_grid(moved, request.grid)
                };
                let by = [to[0] - start[0], to[1] - start[1]];
                for (joint, start) in joints.iter() {
                    self.design.joints[*joint].at = [start[0] + by[0], start[1] + by[1]];
                }
                self.joints = self.design.positions();
                self.analysis = Analysis::of(&self.design);
            }
            Gesture::Draw { to, .. } => *to = snapped,
            Gesture::Hand(grip) => {
                let pulled = Rules::of(&self.design).pull(&self.joints, *grip, at);
                let is_stopped = outside(&self.design, &pulled, EXACT).is_some()
                    && outside(&self.design, &self.joints, PUSHED).is_none();
                if !is_stopped && off_rack(&self.design, &pulled).is_none() {
                    self.joints = pulled;
                }
                // The motors go on from where the hand leaves the links.
                self.simulation = None;
                self.stopped = None;
            }
            Gesture::Pull => {
                if let Some(simulation) = &mut self.simulation {
                    simulation.drag(at);
                }
            }
            Gesture::Place { joint, .. } => {
                self.design.joints[*joint].at = on_grid(at, request.grid);
                self.joints = self.design.positions();
                self.analysis = Analysis::of(&self.design);
            }
        }
    }

    fn release(&mut self, request: &FrameRequest) -> Result<()> {
        match std::mem::replace(&mut self.gesture, Gesture::Nothing) {
            Gesture::Nothing | Gesture::Hand(_) => Ok(()),
            Gesture::Pull => {
                if let Some(simulation) = &mut self.simulation {
                    simulation.let_go();
                }
                Ok(())
            }
            Gesture::Move { before, .. } | Gesture::Place { before, .. } => {
                let checked = self.design.check();
                if checked.is_err() {
                    self.design = *before;
                } else {
                    self.record(*before);
                }
                self.renew();
                checked
            }
            Gesture::Draw { from, to } => {
                if distance(from, to) < request.reach {
                    return Ok(());
                }
                self.add_drawn([from, to])
            }
        }
    }

    fn add_drawn(&mut self, ends: [Position; 2]) -> Result<()> {
        let tool = self.tool;
        let mut added = 0;
        self.change(|design| {
            let ends = ends.map(|at| joint_or_new(design, at));
            added = match tool {
                Some(Tool::Spring) => add_spring(design, ends)?,
                Some(Tool::Gears) => add_gears(design, ends)?,
                Some(Tool::Rack) => add_rack(design, ends)?,
                Some(Tool::Cam) => add_cam(design, ends)?,
                _ => add_link(design, ends)?,
            };
            Ok(())
        })?;
        self.selected = vec![added];
        Ok(())
    }

    /// Ends what is being drawn at a length that a person typed, in the direction
    /// of the mouse. If nothing is being drawn, the first side of the selected
    /// link gets that length.
    pub fn set_typed_length(&mut self, text: &str) -> Result<()> {
        let length = values::above_zero(values::parse(text)?, "length")?;
        if let Gesture::Draw { from, to } = self.gesture {
            let now = distance(from, to);
            let direction = if now > 0. {
                [(to[0] - from[0]) / now, (to[1] - from[1]) / now]
            } else {
                [1., 0.]
            };
            let end = [0, 1].map(|axis| from[axis] + direction[axis] * length);
            self.gesture = Gesture::Nothing;
            return self.add_drawn([from, end]);
        }
        match self.selected[..] {
            [id] if self.design.link(id).is_some() => {
                self.change(|design| set_length(design, id, 0, length))
            }
            _ => Err("Select a link to give it a length.".into()),
        }
    }

    fn shown(&self, request: &FrameRequest) -> Frame {
        let joints = self.design.joints.iter().zip(&self.joints).enumerate();
        Frame {
            revision: self.revision,
            is_running: self.is_running,
            is_at_start: self.is_at_start(),
            time: format!("{:.2} s", self.steps as f64 / RATE),
            speed: self.speed,
            has_gravity: self.design.has_gravity,
            stopped: self.stopped.clone(),
            advice: self.analysis.advice(&self.design),
            overload: self.overload(),
            tool: self.tool,
            joints: joints
                .map(|(index, (joint, at))| ShownJoint {
                    id: joint.id,
                    name: joint.name.clone(),
                    at: *at,
                    slides: match joint.ground {
                        Ground::Slider { angle } => Some(angle),
                        Ground::Free | Ground::Fixed => None,
                    },
                    is_fixed: joint.ground == Ground::Fixed,
                    motor: joint.motor.map(|motor| motor.speed >= 0.),
                    limits: self.shown_limits(index),
                })
                .collect(),
            links: self
                .design
                .links
                .iter()
                .map(|link| ShownLink {
                    id: link.id,
                    name: link.name.clone(),
                    joints: self.design.indices(&link.joints),
                    lengths: self.lengths(link),
                })
                .collect(),
            springs: self
                .design
                .springs
                .iter()
                .map(|spring| ShownSpring {
                    id: spring.id,
                    joints: self.design.indices(&spring.joints),
                })
                .collect(),
            wheels: self.shown_wheels(),
            paths: self.paths(),
            drawn: match self.gesture {
                Gesture::Draw { from, to } => Some([from, to]),
                _ => None,
            },
            hovered: self.hovered,
            selected: self.selected.clone(),
            part: match self.selected[..] {
                [id] => self.part(id),
                _ => None,
            },
            scopes: self.scopes(request.scope_size),
            sliders: self
                .design
                .sliders
                .iter()
                .map(|it| self.slider(it))
                .collect(),
        }
    }

    fn shown_limits(&self, joint: usize) -> Option<ShownLimits> {
        let hinge = Hinge::of(&self.design, joint)?;
        let [lowest, highest] = hinge.limits?;
        Some(ShownLimits {
            start: hinge.start(&self.joints),
            lowest,
            highest,
            angle: hinge.angle(&self.joints),
        })
    }

    fn lengths(&self, link: &Link) -> Vec<ShownLength> {
        let joints = self.design.indices(&link.joints);
        let sides = values::sides(joints.len()).iter().enumerate();
        sides
            .map(|(index, [one, other])| {
                let length = self
                    .design
                    .length_of([link.joints[*one], link.joints[*other]]);
                ShownLength {
                    joints: [joints[*one], joints[*other]],
                    text: format!("{} mm", values::rounded(length)),
                    row: values::LENGTH + index,
                }
            })
            .collect()
    }

    /// The path of each traced joint: for a whole turn if one motor moves
    /// everything, and else where the joint has been.
    fn paths(&self) -> Vec<Vec<Position>> {
        let has_turn = self.analysis.freedom == 1;
        let turn = self.analysis.turn.as_ref().filter(|_| has_turn);
        let traced =
            (0..self.design.joints.len()).filter(|joint| self.design.joints[*joint].is_traced);
        traced
            .map(|joint| match turn {
                Some(turn) => turn.poses.iter().map(|pose| pose[joint]).collect(),
                None => self.trails[joint].clone(),
            })
            .collect()
    }

    fn part(&self, id: u32) -> Option<Part> {
        let item = Item::of(&self.design, id)?;
        let quantities = self.quantities(id);
        let reading = |quantity: &Quantity| {
            let value = match &self.simulation {
                Some(simulation) => simulation.measure(item, *quantity)?,
                None => self.still(item, *quantity)?,
            };
            Some(format!(
                "{} = {}",
                quantity.name(),
                text_of(value, *quantity)
            ))
        };
        Some(Part {
            index: id,
            name: values::name(&self.design, id)?,
            readings: self
                .facts(item)
                .into_iter()
                .chain(quantities.iter().filter_map(reading))
                .collect(),
            values: values::of(&self.design, id),
            quantities: quantities
                .iter()
                .map(|quantity| QuantityChoice {
                    id: *quantity,
                    name: quantity.name(),
                })
                .collect(),
            motion: self.shown_motion(item),
        })
    }

    /// What follows from the sizes of gears and cams.
    fn facts(&self, item: Item) -> Vec<String> {
        match item {
            Item::Gears(index) => {
                let gears = &self.design.gears[index];
                let [first, second] = gears.teeth.map(f64::from);
                let wheels = mesh::wheels(&self.design);
                let wheel = wheels.iter().find(|wheel| wheel.gears.contains(&gears.id));
                let way = if gears.is_internal {
                    "the same way"
                } else {
                    "opposite ways"
                };
                let mut facts = vec![format!(
                    "Ratio = {} : 1, {way}",
                    values::rounded(second / first)
                )];
                facts.extend(
                    wheel.map(|wheel| format!("Module = {} mm", values::rounded(wheel.module()))),
                );
                facts
            }
            Item::Cam(index) => {
                let track = Track::of(&self.design, &self.design.cams[index]);
                let fact = |track: Track| format!("Pressure angle up to {:.0}°", track.steepest());
                track.map(fact).into_iter().collect()
            }
            Item::Rack(index) => {
                let rack = &self.design.racks[index];
                let Some(bar) = mesh::Bar::of(&self.design, rack) else {
                    return Vec::new();
                };
                let travel = bar.pitch * f64::from(rack.teeth);
                vec![
                    format!("One turn moves it by {} mm", values::rounded(travel)),
                    format!("Module = {} mm", values::rounded(bar.pitch / PI)),
                ]
            }
            _ => Vec::new(),
        }
    }

    /// The way of a motor with limits from the first position on.
    fn sweep(&self, joint: usize) -> Option<Sweep> {
        let motor = self.design.joints[joint].motor?;
        sweep_of(&self.design, joint, 0., motor.speed / 60. * TAU)
    }

    fn motor_cycle(&self) -> Option<Vec<f64>> {
        let mut motors = self.design.motors();
        let (joint, _) = motors.next().filter(|_| motors.next().is_none())?;
        let mut sweep = self.sweep(joint)?;
        let step = 2. * sweep.duration / CYCLE_STEPS as f64;
        let angles = (0..=CYCLE_STEPS).map(|_| {
            let (angle, _) = sweep.state();
            sweep.advance(step);
            angle.to_degrees()
        });
        Some(angles.collect())
    }

    /// The lift of a cam over one turn.
    fn shown_lift(&self, cam: usize) -> Option<ShownMotion> {
        let cam = &self.design.cams[cam];
        let track = Track::of(&self.design, cam)?;
        // A hair before the end, which is the start again.
        let places: Vec<_> = (0..=CURVE_PIECES)
            .map(|piece| TAU * (piece as f64 / CURVE_PIECES as f64).min(1. - 1e-9))
            .collect();
        let accelerations: Vec<_> = places.iter().map(|it| track.distance(*it)[2]).collect();
        let most = |numbers: &[f64]| {
            numbers
                .iter()
                .fold(1e-9, |most: f64, it| most.max(it.abs()))
        };
        let steepest = most(&accelerations);
        let turning = link_angles(&self.design, &self.joints)[track.link];
        let toward = mesh::direction(self.joints[track.center], self.joints[track.follower]);
        Some(ShownMotion {
            kind: "lift",
            points: if cam.profile.is_empty() {
                let [rise, rest, fall] = cam.angles.map(|angle| angle / 360.);
                let ends = [
                    [rise, 1.],
                    [rise + rest, 1.],
                    [rise + rest + fall, 0.],
                    [1., 0.],
                ];
                let mut points = vec![[0., 0.]];
                for point in ends {
                    let last = points.last().map_or(0., |[at, _]| *at);
                    if point[0] - last >= LEAST_APART {
                        points.push(point);
                    }
                }
                if let Some(last) = points.last_mut() {
                    *last = [1., 0.];
                }
                points
            } else {
                cam.profile.clone()
            },
            speeds: places.iter().map(|it| track.height(*it)).collect(),
            accelerations: accelerations.iter().map(|it| it / steepest).collect(),
            now: Some(track.place(toward, turning) / TAU),
            facts: vec![format!("Pressure angle up to {:.0}°", track.steepest())],
        })
    }

    fn shown_motion(&self, item: Item) -> Option<ShownMotion> {
        let joint = match item {
            Item::Joint(joint) => joint,
            Item::Cam(cam) => return self.shown_lift(cam),
            _ => return None,
        };
        let sweep = self.sweep(joint)?;
        let curve: &Curve = sweep.curve();
        let motion = self.design.joints[joint].motion.clone().unwrap_or_default();
        let times = (0..=CURVE_PIECES).map(|piece| piece as f64 / CURVE_PIECES as f64);
        let accelerations: Vec<_> = times.clone().map(|time| curve.acceleration(time)).collect();
        let steepest = accelerations
            .iter()
            .fold(1e-9, |most: f64, it| most.max(it.abs()));
        let turns_per_minute = sweep.speed / TAU * 60.;
        let points = motion.points();
        let highest = points.iter().map(|[_, speed]| *speed).fold(0., f64::max);
        let mut facts = vec![
            format!("Top speed = {:.1} rpm", turns_per_minute * highest),
            format!("One way takes {:.2} s", sweep.duration),
            format!(
                "Top acceleration = {:.0}°/s²",
                sweep.most_acceleration().to_degrees()
            ),
        ];
        let wanted = self.design.joints[joint].motor?.speed.abs();
        if turns_per_minute < wanted * 0.999 {
            facts.push("Slower than the motor, because of its max. acceleration".into());
        }
        let now = self.simulation.as_ref().and_then(|simulation| {
            let place = self.design.motors().position(|(motor, _)| motor == joint)?;
            // The second half of the time is the way back.
            Some(simulation.sweep_time(place)? * 2. % 1.)
        });
        Some(ShownMotion {
            kind: "motion",
            points,
            speeds: times.map(|time| curve.speed(time)).collect(),
            accelerations: accelerations.iter().map(|it| it / steepest).collect(),
            now,
            facts,
        })
    }

    /// What goes wrong while the mechanism still moves.
    fn overload(&self) -> Option<String> {
        let lifted = self.simulation.as_ref();
        if let Some((cam, gap)) = lifted.and_then(|simulation| simulation.lifted_off(LIFTED)) {
            return Some(format!(
                "The roller left {} by up to {}. A spring can hold it there.",
                self.design.cams[cam].name,
                text_of(gap / 1e3, Quantity::Length)
            ));
        }
        self.design.motors().find_map(|(index, _)| {
            let joint = &self.design.joints[index];
            let most = joint.motion.as_ref()?.most_torque? / 1e3;
            let needed = *self.torques.get(index)?;
            (needed > most).then(|| {
                format!(
                    "The motor at {} needs up to {}, but it has {}.",
                    joint.name,
                    text_of(needed, Quantity::Torque),
                    text_of(most, Quantity::Torque)
                )
            })
        })
    }

    /// Changes how a motor moves between its limits, or how a cam lifts. A drag
    /// of a point is one step to undo.
    pub fn set_curve(&mut self, item: u32, points: Vec<CurvePoint>, is_first: bool) -> Result<()> {
        let undo = self.undo.len();
        self.change(|design| {
            if let Some(cam) = design.cam_mut(item) {
                cam.profile = points;
                return Ok(());
            }
            let joint = design.joint_mut(item).ok_or("The item does not exist.")?;
            if joint.motor.is_none() || joint.limits.is_none() {
                return Err("Only a motor with limits has a curve.".into());
            }
            let motion = joint.motion.get_or_insert_default();
            motion.curve = points;
            motion.check()
        })?;
        if !is_first && undo > 0 && self.undo.len() > undo {
            self.undo.pop();
        }
        Ok(())
    }

    /// What can be told without a simulation.
    fn still(&self, item: Item, quantity: Quantity) -> Option<f64> {
        match (item, quantity) {
            (Item::Joint(joint), Quantity::X) => Some(self.joints[joint][0] / 1e3),
            (Item::Joint(joint), Quantity::Y) => Some(self.joints[joint][1] / 1e3),
            (Item::Link(link), Quantity::Angle) => {
                let angles = link_angles(&self.design, &self.joints);
                Some(angles[link].to_degrees())
            }
            (Item::Spring(spring), Quantity::Length) => {
                let ends = self.design.indices(&self.design.springs[spring].joints);
                Some(distance(self.joints[ends[0]], self.joints[ends[1]]) / 1e3)
            }
            _ => None,
        }
    }

    fn slider(&self, slider: &Slider) -> SliderFrame {
        let value = values::number(&self.design, slider.item, slider.row).unwrap_or(slider.lowest);
        let position = (value - slider.lowest) / (slider.highest - slider.lowest);
        let name = values::name(&self.design, slider.item).unwrap_or_default();
        let values = values::of(&self.design, slider.item);
        let row = values.into_iter().find(|value| value.row == slider.row);
        let (row, text) = match row {
            Some(Value {
                name,
                kind: Row::Text { text },
                ..
            }) => (name, text),
            _ => Default::default(),
        };
        SliderFrame {
            title: format!("{name}: {row}"),
            text,
            position: position.clamp(0., 1.),
        }
    }

    fn scopes(&self, [width, height]: [f64; 2]) -> Vec<ScopeFrame> {
        let plots = self.design.plots.iter().zip(&self.records);
        plots
            .map(|(plot, record)| {
                let name = values::name(&self.design, plot.item).unwrap_or_default();
                let seconds_per_column = plot.seconds / width.max(1.);
                ScopeFrame {
                    title: format!("{name}: {}", plot.quantity.name()),
                    seconds_per_column,
                    grid_step: grid_step(plot.seconds),
                    plots: vec![plot_frame(
                        plot.quantity,
                        columns(record, seconds_per_column, width as usize),
                        height,
                    )],
                }
            })
            .collect()
    }
}

/// The lowest and the highest value of each column. The newest is last.
fn columns(record: &[f64], seconds: f64, count: usize) -> Vec<[Option<f64>; 2]> {
    let per_column = seconds * SAMPLE_RATE;
    let mut columns: Vec<_> = (0..count)
        .map(|ago| {
            // A column between two values shows the nearest one.
            let end = record
                .len()
                .checked_sub((ago as f64 * per_column) as usize)?;
            let start = ((ago + 1) as f64 * per_column) as usize;
            let start = record.len().saturating_sub(start).min(end.checked_sub(1)?);
            let values = &record[start..end];
            let lowest = values.iter().copied().fold(f64::INFINITY, f64::min);
            let highest = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            Some([lowest, highest])
        })
        .map(|column| column.map_or([None; 2], |column| column.map(Some)))
        .collect();
    columns.reverse();
    columns
}

fn plot_frame(quantity: Quantity, columns: Vec<[Option<f64>; 2]>, height: f64) -> PlotFrame {
    let values = columns.iter().flatten().flatten().copied();
    let lowest = values.clone().fold(f64::INFINITY, f64::min);
    let highest = values.fold(f64::NEG_INFINITY, f64::max);
    let is_empty = lowest > highest;
    let (low, high) = if is_empty {
        (0., 0.)
    } else {
        (lowest, highest)
    };
    let middle = (low + high) / 2.;
    // A value that stays the same is a line in the middle, not enlarged noise.
    let range = (high - low).max(middle.abs() * 1e-3).max(1e-9);
    let text = |value| {
        if is_empty {
            "–".to_owned()
        } else {
            text_of(value, quantity)
        }
    };
    PlotFrame {
        unit: quantity.unit(),
        middle: height / 2.,
        factor: height * 0.85 / range,
        offset: -middle,
        highest: text(high),
        lowest: text(low),
        columns,
        frequency: None,
    }
}

/// A round share of a time, for the lines of a grid.
fn grid_step(seconds: f64) -> f64 {
    let rough = seconds / 5.;
    let ten = 10_f64.powf(rough.log10().floor());
    let steps = [1., 2., 5., 10.].map(|step| step * ten);
    steps
        .into_iter()
        .find(|step| *step >= rough)
        .unwrap_or(rough)
}

fn text_of(value: f64, quantity: Quantity) -> String {
    let (value, unit) = match quantity {
        Quantity::X | Quantity::Y | Quantity::Length => (value * 1e3, "mm"),
        Quantity::Speed => (value * 1e3, "mm/s"),
        Quantity::Torque => (value * 1e3, "mN·m"),
        _ => (value, quantity.unit()),
    };
    let digits = match value.abs() {
        size if size >= 1000. => 0,
        size if size >= 100. => 1,
        size if size >= 1. => 2,
        _ => 3,
    };
    let text = format!("{value:.digits$}");
    // A value that rounds to nothing has no sign.
    let is_zero = text
        .trim_start_matches('-')
        .chars()
        .all(|it| "0.".contains(it));
    let text = if is_zero { "0" } else { &text };
    match unit {
        "°" | "°/s" => format!("{text}{unit}"),
        _ => format!("{text} {unit}"),
    }
}

fn trim<T>(record: &mut Vec<T>, most: usize) {
    if record.len() > most * 2 {
        record.drain(..record.len() - most);
    }
}

fn on_grid(at: Position, grid: f64) -> Position {
    if grid > 0. {
        at.map(|side| (side / grid).round() * grid)
    } else {
        at
    }
}

fn from_side([x, y]: Position, [one, other]: [Position; 2]) -> f64 {
    let along = [other[0] - one[0], other[1] - one[1]];
    let square = along[0] * along[0] + along[1] * along[1];
    let share = if square > 0. {
        (((x - one[0]) * along[0] + (y - one[1]) * along[1]) / square).clamp(0., 1.)
    } else {
        0.
    };
    distance(
        [x, y],
        [one[0] + share * along[0], one[1] + share * along[1]],
    )
}

fn is_inside([x, y]: Position, sides: impl Iterator<Item = [Position; 2]>) -> bool {
    let crossings = sides.filter(|[one, other]| {
        (one[1] > y) != (other[1] > y)
            && x < (other[0] - one[0]) * (y - one[1]) / (other[1] - one[1]) + one[0]
    });
    crossings.count() % 2 == 1
}

fn add_joint(design: &mut Design, at: Position) -> u32 {
    let id = design.next_id();
    let is_free = |name: &String| design.joints.iter().all(|joint| joint.name != *name);
    let letter = |index: usize| {
        let letter = char::from(b'A' + (index % 26) as u8);
        match index / 26 {
            0 => letter.to_string(),
            round => format!("{letter}{round}"),
        }
    };
    let name = (0..).map(letter).find(is_free).unwrap_or_default();
    design.joints.push(Joint {
        id,
        name,
        at,
        ground: Ground::Free,
        motor: None,
        is_traced: false,
        limits: None,
        motion: None,
        friction: 0.,
        slider_friction: 0.,
        coefficient: 0.,
        pin_diameter: None,
        drag: 0.,
        slider_drag: 0.,
    });
    id
}

fn joint_or_new(design: &mut Design, at: Position) -> u32 {
    match design.joints.iter().find(|joint| joint.at == at) {
        Some(joint) => joint.id,
        None => add_joint(design, at),
    }
}

fn free_name<'a>(kind: &str, names: impl Iterator<Item = &'a String> + Clone) -> String {
    (1..)
        .map(|number| format!("{kind} {number}"))
        .find(|name| names.clone().all(|other| other != name))
        .unwrap_or_default()
}

fn add_link(design: &mut Design, joints: [u32; 2]) -> Result<u32> {
    let is_there = |link: &Link| joints.iter().all(|joint| link.joints.contains(joint));
    if design.links.iter().any(is_there) {
        return Err("A link connects these joints already.".into());
    }
    let id = design.next_id();
    let name = free_name("Link", design.links.iter().map(|link| &link.name));
    design.links.push(Link {
        id,
        name,
        joints: joints.to_vec(),
        mass: None,
        thickness: None,
    });
    Ok(id)
}

fn add_spring(design: &mut Design, joints: [u32; 2]) -> Result<u32> {
    let id = design.next_id();
    let name = free_name("Spring", design.springs.iter().map(|spring| &spring.name));
    design.springs.push(Spring {
        id,
        name,
        joints,
        stiffness: 0.1,
        rest_length: design.length_of(joints),
        damping: 0.,
    });
    Ok(id)
}

/// The link at a joint that a wheel can turn with: the one with the motor, or
/// else one that does not lead to the other wheel.
fn link_for_wheel(design: &Design, joint: u32, other: u32) -> Option<u32> {
    let motor = design.joint(joint).and_then(|joint| joint.motor);
    let mut links = design
        .links_at(joint)
        .filter(|link| !link.joints.contains(&other));
    motor
        .map(|motor| motor.link)
        .or_else(|| links.next().map(|link| link.id))
}

/// Adds a short link that shows how a wheel turns, with a joint to use it.
fn add_handle(design: &mut Design, joint: u32, length: f64) -> Result<u32> {
    let [x, y] = design.joint(joint).ok_or("The joint does not exist.")?.at;
    let end = add_joint(design, [x, y + length]);
    let id = add_link(design, [joint, end])?;
    let names = design.links.iter().map(|link| &link.name);
    let name = free_name("Wheel", names);
    if let Some(link) = design.link_mut(id) {
        link.name = name;
    }
    Ok(id)
}

fn fix(design: &mut Design, joint: u32) {
    if let Some(joint) = design.joint_mut(joint) {
        joint.ground = Ground::Fixed;
    }
}

fn add_gears(design: &mut Design, joints: [u32; 2]) -> Result<u32> {
    if !design.are_held_apart(joints) {
        for joint in joints {
            fix(design, joint);
        }
    }
    let [one, other] = joints;
    let mut links = [
        link_for_wheel(design, one, other),
        link_for_wheel(design, other, one),
    ];
    // New wheels get the same size of teeth as those that they touch.
    let mut teeth = [TEETH; 2];
    let wheels = mesh::wheels(design);
    let known = [0, 1].into_iter().find_map(|side| {
        let index = design.joint_index(joints[side])?;
        let is_same = |wheel: &&Wheel| {
            let link = wheel.link.map(|link| design.links[link].id);
            wheel.joint == index && link.is_some() && link == links[side] && !wheel.is_ring
        };
        Some((side, wheels.iter().find(is_same)?))
    });
    if let Some((side, wheel)) = known {
        let rest = design.length_of(joints) - wheel.radius;
        let count = (2. * rest / wheel.module()).round().max(6.) as u32;
        teeth[side] = wheel.teeth;
        teeth[1 - side] = count;
        // The new wheel moves a little, so that its teeth fit exactly.
        if design.links_at(joints[1 - side]).next().is_none() {
            let from = design.joints[wheel.joint].at;
            let length = wheel.radius + wheel.module() * f64::from(count) / 2.;
            let now = design.length_of(joints);
            if let Some(joint) = design.joint_mut(joints[1 - side]) {
                joint.at =
                    [0, 1].map(|axis| from[axis] + (joint.at[axis] - from[axis]) * length / now);
            }
        }
    }
    let sum = f64::from(teeth[0] + teeth[1]);
    for side in [0, 1] {
        if links[side].is_none() {
            let radius = design.length_of(joints) * f64::from(teeth[side]) / sum;
            links[side] = Some(add_handle(design, joints[side], radius * HANDLE)?);
        }
    }
    let id = design.next_id();
    let name = free_name("Gears", design.gears.iter().map(|gears| &gears.name));
    design.gears.push(Gears {
        id,
        name,
        joints,
        links,
        teeth,
        is_internal: false,
    });
    Ok(id)
}

/// Adds a rack across the end of a line from the middle of a wheel.
fn add_rack(design: &mut Design, [joint, end]: [u32; 2]) -> Result<u32> {
    let bars = design
        .links_at(end)
        .filter(|link| !link.joints.contains(&joint));
    let known = bars.map(|link| link.id).next();
    let index = design
        .joint_index(joint)
        .ok_or("The joint does not exist.")?;
    let link = link_for_wheel(design, joint, end);
    let wheels = mesh::wheels(design);
    let wheel = wheels.iter().find(|wheel| {
        let turns_with = wheel.link.map(|link| design.links[link].id);
        wheel.joint == index && link.is_some() && turns_with == link && !wheel.is_ring
    });
    let teeth = wheel.map_or(TEETH, |wheel| wheel.teeth);
    let ends = [joint, end].map(|id| design.joint(id).map(|joint| joint.at));
    let [Some(from), Some(to)] = ends else {
        return Err("The joint does not exist.".into());
    };
    // A wheel that is there already keeps its size.
    let radius = wheel.map_or(distance(from, to), |wheel| wheel.radius);
    let link = match link {
        Some(link) => link,
        None => add_handle(design, joint, radius * HANDLE)?,
    };
    let bar = match known {
        Some(bar) => bar,
        None => {
            fix(design, joint);
            let toward = mesh::direction(from, to);
            let (sine, cosine) = toward.sin_cos();
            // Half a turn of the wheel fits on each side.
            let corner = |way: f64| {
                let along = way * PI * radius;
                [
                    from[0] + radius * cosine - along * sine,
                    from[1] + radius * sine + along * cosine,
                ]
            };
            let angle = toward.to_degrees() + 90.;
            let angle = if angle > 90. { angle - 180. } else { angle };
            let other = add_joint(design, corner(1.));
            for (id, at) in [(end, corner(-1.)), (other, corner(1.))] {
                if let Some(joint) = design.joint_mut(id) {
                    joint.at = at;
                    joint.ground = Ground::Slider { angle };
                }
            }
            let bar = add_link(design, [end, other])?;
            if let Some(bar) = design.link_mut(bar) {
                bar.name = "Bar".into();
            }
            bar
        }
    };
    let id = design.next_id();
    let name = free_name("Rack", design.racks.iter().map(|rack| &rack.name));
    design.racks.push(Rack {
        id,
        name,
        joint,
        link,
        bar,
        teeth,
    });
    Ok(id)
}

fn add_cam(design: &mut Design, [joint, follower]: [u32; 2]) -> Result<u32> {
    let length = design.length_of([joint, follower]);
    let link = match link_for_wheel(design, joint, follower) {
        Some(link) => link,
        None => {
            fix(design, joint);
            add_handle(design, joint, length * HANDLE)?
        }
    };
    if design.links_at(follower).next().is_none() {
        // A rod that slides away from the cam.
        let ends = [joint, follower].map(|id| design.joint(id).map(|joint| joint.at));
        let [Some(from), Some(to)] = ends else {
            return Err("The joint does not exist.".into());
        };
        let end = [0, 1].map(|axis| to[axis] + (to[axis] - from[axis]) / length * ROD);
        let end = add_joint(design, end);
        let angle = mesh::direction(from, to).to_degrees();
        for id in [follower, end] {
            if let Some(joint) = design.joint_mut(id) {
                joint.ground = Ground::Slider { angle };
            }
        }
        let rod = add_link(design, [follower, end])?;
        if let Some(rod) = design.link_mut(rod) {
            rod.name = "Follower".into();
        }
    }
    let id = design.next_id();
    let name = free_name("Cam", design.cams.iter().map(|cam| &cam.name));
    design.cams.push(Cam {
        id,
        name,
        joint,
        link,
        follower,
        roller: (length / 5.).min(6.),
        lift: length / 4.,
        angles: [120., 60., 120.],
        profile: Vec::new(),
    });
    Ok(id)
}

fn toggle_motor(design: &mut Design, joint: usize) -> Result<()> {
    let Joint { id, motor, .. } = design.joints[joint];
    if motor.is_some() {
        design.joints[joint].motor = None;
        design.joints[joint].motion = None;
        design.drop_loose();
        return Ok(());
    }
    let taken: Vec<_> = design.motors().map(|(_, motor)| motor.link).collect();
    let link = design
        .links_at(id)
        .find(|link| !taken.contains(&link.id))
        .ok_or("A motor needs a link to turn.")?
        .id;
    design.joints[joint].ground = Ground::Fixed;
    design.joints[joint].motor = Some(Motor {
        link,
        speed: MOTOR_SPEED,
    });
    Ok(())
}

/// Whether only one link holds a joint.
fn is_loose(design: &Design, joint: usize) -> bool {
    let joint = &design.joints[joint];
    let has_spring = design
        .springs
        .iter()
        .any(|spring| spring.joints.contains(&joint.id));
    joint.ground == Ground::Free && !has_spring && design.links_at(joint.id).count() == 1
}

/// Gives a link another length, while all other links keep theirs.
pub fn set_length(design: &mut Design, link: u32, side: usize, length: f64) -> Result<()> {
    let link = design.link(link).ok_or("The link does not exist.")?;
    let joints = design.indices(&link.joints);
    let sides = values::sides(joints.len());
    let lengths: Vec<_> = sides
        .iter()
        .enumerate()
        .map(|(index, [one, other])| {
            let [one, other] = [joints[*one], joints[*other]];
            let now = distance(design.joints[one].at, design.joints[other].at);
            (one, other, if index == side { length } else { now })
        })
        .collect();
    let id = link.id;
    // An end that nothing else holds moves alone, so that the other one stays
    // where a person put it.
    if let ([one, other], [(_, _, length)]) = (&joints[..], &lengths[..]) {
        let ends = [(*one, *other), (*other, *one)];
        let loose = ends.into_iter().find(|(_, end)| is_loose(design, *end));
        let now = distance(design.joints[*one].at, design.joints[*other].at);
        if let Some((start, end)) = loose.filter(|_| now > 0.) {
            let (from, to) = (design.joints[start].at, design.joints[end].at);
            design.joints[end].at =
                [0, 1].map(|axis| from[axis] + (to[axis] - from[axis]) * length / now);
            return Ok(());
        }
    }
    let joints = with_lengths(design, id, &lengths)
        .ok_or("The links cannot be put together with that length.")?;
    for (joint, at) in design.joints.iter_mut().zip(joints) {
        joint.at = at;
    }
    Ok(())
}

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
