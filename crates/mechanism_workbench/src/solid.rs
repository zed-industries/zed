//! Plans the solid parts that a mechanism becomes: flat plates in layers, so
//! that the links pass over each other, with pins through the joints.

use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

type Position = [f64; 2];

/// The room between two layers.
const LAYER_GAP: f64 = 0.5;
/// How much wider a hole is than its pin.
const PIN_CLEARANCE: f64 = 0.4;
/// The least room between two parts that pass each other in one layer.
const PASSING_ROOM: f64 = 0.5;
/// The least material on each side of a hole.
const THINNEST_WALL: f64 = 1.;
/// The most ways to stack the links that are tried.
const MOST_TRIES: usize = 200_000;
/// How many steps a turn of the motor has in the motion study.
const TURN_STEPS: i32 = 72;
const FRAME: &str = "Frame";

/// What the simulator tells about a mechanism. Lengths are in millimetres and
/// angles in degrees.
#[derive(Clone, Debug, Deserialize)]
pub struct SolidSource {
    pub design: SourceDesign,
    /// Positions of all joints while the mechanism moves.
    pub poses: Vec<Vec<Position>>,
    /// The smallest and the largest place of each slider on its line, from its
    /// first position.
    travels: Vec<Option<[f64; 2]>>,
    /// The angles between which the motor turns, if there is one motor.
    pub motor_range: Option<[f64; 2]>,
    /// How thick each link is.
    thicknesses: Vec<f64>,
    /// How far each joint may turn from its first position, if it has limits.
    limits: Vec<Option<[f64; 2]>>,
    /// The angles of a motor with limits while it goes there and back once.
    #[serde(default)]
    motor_angles: Option<Vec<f64>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SourceDesign {
    #[serde(default)]
    pub joints: Vec<SourceJoint>,
    #[serde(default)]
    pub links: Vec<SourceLink>,
    #[serde(default)]
    pub springs: Vec<SourceSpring>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SourceJoint {
    pub id: u32,
    pub name: String,
    pub at: Position,
    #[serde(default)]
    ground: Ground,
    motor: Option<Motor>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Ground {
    #[default]
    Free,
    Fixed,
    Slider {
        angle: f64,
    },
}

#[derive(Clone, Debug, Deserialize)]
struct Motor {
    link: u32,
    speed: f64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SourceLink {
    id: u32,
    pub name: String,
    pub joints: Vec<u32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SourceSpring {
    name: String,
}

/// The sizes of the parts, in millimetres, which a person can change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sizes {
    pub frame_thickness: f64,
    pub width: f64,
    pub pin: f64,
}

impl Default for Sizes {
    fn default() -> Self {
        Self {
            frame_thickness: 4.,
            width: 14.,
            pin: 6.,
        }
    }
}

impl Sizes {
    fn check(&self) -> Result<()> {
        let Self {
            frame_thickness,
            width,
            pin,
        } = *self;
        ensure!(
            [frame_thickness, width, pin]
                .iter()
                .all(|size| size.is_finite() && *size > 0. && *size <= 1000.),
            "The sizes have to be between 0 and 1000 mm."
        );
        let least = pin + PIN_CLEARANCE + 2. * THINNEST_WALL;
        ensure!(
            width >= least,
            "The links have to be at least {least} mm wide to hold a pin of {pin} mm."
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// The frame is the first one.
    pub parts: Vec<Part>,
    pub joints: Vec<PlannedJoint>,
    pub motion: Option<Motion>,
    pub left_out: Vec<String>,
    pub warnings: Vec<String>,
    sizes: Sizes,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub name: String,
    /// The frame is in layer 0, at the back.
    pub layer: usize,
    pub thickness: f64,
    /// The corners of a plate, if it is more than a bar.
    plate: Vec<Position>,
    bars: Vec<[Position; 2]>,
    /// The pins with the layer that each one reaches down to.
    pins: Vec<(Position, usize)>,
    /// Holes are slots without a length.
    slots: Vec<[Position; 2]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlannedJoint {
    pub name: String,
    /// The places of the two parts in the plan.
    parts: [usize; 2],
    at: Position,
    /// The angle of the line on which it slides.
    slides: Option<f64>,
    /// The angles between which it turns, from the first position.
    limits: Option<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Motion {
    /// The place of the joint in the plan.
    joint: usize,
    keys: Vec<(i32, f64)>,
}

fn minus(a: Position, b: Position) -> Position {
    [a[0] - b[0], a[1] - b[1]]
}

fn cross(a: Position, b: Position) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}

fn distance(a: Position, b: Position) -> f64 {
    let [x, y] = minus(a, b);
    x.hypot(y)
}

fn distance_to_line(point: Position, [from, to]: [Position; 2]) -> f64 {
    let along = minus(to, from);
    let length = along[0] * along[0] + along[1] * along[1];
    if length == 0. {
        return distance(point, from);
    }
    let offset = minus(point, from);
    let share = ((offset[0] * along[0] + offset[1] * along[1]) / length).clamp(0., 1.);
    distance(
        point,
        [from[0] + along[0] * share, from[1] + along[1] * share],
    )
}

/// The corners of the smallest shape without dents that holds all points,
/// counterclockwise.
fn hull(points: &[Position]) -> Vec<Position> {
    let mut sorted = points.to_vec();
    sorted.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    sorted.dedup();
    if sorted.len() < 3 {
        return sorted;
    }
    let half = |points: &mut dyn Iterator<Item = Position>| {
        let mut corners: Vec<Position> = Vec::new();
        for next in points {
            while let [.., before, last] = corners[..]
                && cross(minus(last, before), minus(next, before)) <= 1e-6
            {
                corners.pop();
            }
            corners.push(next);
        }
        corners.pop();
        corners
    };
    let mut corners = half(&mut sorted.iter().copied());
    corners.extend(half(&mut sorted.iter().rev().copied()));
    corners
}

/// The lines around a shape without dents, or the one line between two points.
fn edges(corners: &[Position]) -> Vec<[Position; 2]> {
    match corners {
        [] => Vec::new(),
        [only] => vec![[*only, *only]],
        [from, to] => vec![[*from, *to]],
        [first, ..] => {
            let next = corners.iter().skip(1).chain([first]);
            corners.iter().zip(next).map(|(a, b)| [*a, *b]).collect()
        }
    }
}

fn is_inside(point: Position, corners: &[Position]) -> bool {
    corners.len() > 2
        && edges(corners)
            .iter()
            .all(|[from, to]| cross(minus(*to, *from), minus(point, *from)) >= 0.)
}

fn distance_to_shape(point: Position, corners: &[Position]) -> f64 {
    if is_inside(point, corners) {
        return 0.;
    }
    let distances = edges(corners)
        .into_iter()
        .map(|edge| distance_to_line(point, edge));
    distances.fold(f64::INFINITY, f64::min)
}

fn distance_between(one: &[Position], other: &[Position]) -> f64 {
    let is_crossing = edges(one).iter().any(|[a, b]| {
        edges(other).iter().any(|[c, d]| {
            let side = |from: &Position, to: &Position, point: &Position| {
                cross(minus(*to, *from), minus(*point, *from))
            };
            side(a, b, c) * side(a, b, d) < 0. && side(c, d, a) * side(c, d, b) < 0.
        })
    });
    if is_crossing {
        return 0.;
    }
    let from_one = one.iter().map(|point| distance_to_shape(*point, other));
    let from_other = other.iter().map(|point| distance_to_shape(*point, one));
    from_one.chain(from_other).fold(f64::INFINITY, f64::min)
}

/// A joint of the mechanism with what it holds together.
struct Pivot<'a> {
    joint: &'a SourceJoint,
    /// The place of the joint in the design.
    index: usize,
    /// The places of its links in the design.
    links: Vec<usize>,
}

impl Pivot<'_> {
    fn is_grounded(&self) -> bool {
        self.joint.ground != Ground::Free
    }

    /// The layers that its pin goes through, from the lowest to the highest.
    fn layers(&self, layer_of: &[usize]) -> [usize; 2] {
        let layers = self.links.iter().map(|link| layer_of[*link]);
        let highest = layers.clone().max().unwrap_or(0);
        let lowest = if self.is_grounded() {
            0
        } else {
            layers.min().unwrap_or(0)
        };
        [lowest, highest]
    }
}

/// Which parts would hit each other if they were in the same layer.
struct Clashes {
    links: Vec<Vec<bool>>,
    /// For each pivot, the links that come near its pin.
    pins: Vec<Vec<bool>>,
    /// For each pivot, the pivots whose pins come near its own.
    pairs_of_pins: Vec<Vec<bool>>,
}

impl Clashes {
    fn find(
        shapes: &[Vec<Vec<Position>>],
        pivots: &[Pivot],
        source: &SolidSource,
        sizes: Sizes,
    ) -> Self {
        let mut links = vec![vec![false; shapes.len()]; shapes.len()];
        for (one, row) in links.iter_mut().enumerate() {
            for (other, clashes) in row.iter_mut().enumerate() {
                *clashes = one != other
                    && shapes[one].iter().zip(&shapes[other]).any(|(one, other)| {
                        distance_between(one, other) < sizes.width + PASSING_ROOM
                    });
            }
        }
        let near_pin = (sizes.width + sizes.pin) / 2. + PASSING_ROOM;
        let places = |pivot: &Pivot| {
            let index = pivot.index;
            source.poses.iter().map(move |pose| pose[index])
        };
        let pins = pivots
            .iter()
            .map(|pivot| {
                let is_near = |(link, shapes): (usize, &Vec<Vec<Position>>)| {
                    !pivot.links.contains(&link)
                        && places(pivot)
                            .zip(shapes)
                            .any(|(pin, shape)| distance_to_shape(pin, shape) < near_pin)
                };
                shapes.iter().enumerate().map(is_near).collect()
            })
            .collect();
        let pairs_of_pins = pivots
            .iter()
            .map(|one| {
                let is_near = |other: &Pivot| {
                    one.index != other.index
                        && places(one)
                            .zip(places(other))
                            .any(|(one, other)| distance(one, other) < sizes.pin + PASSING_ROOM)
                };
                pivots.iter().map(is_near).collect()
            })
            .collect();
        Self {
            links,
            pins,
            pairs_of_pins,
        }
    }

    /// The links and the pins that are in the way of a pin.
    fn of_pins(&self, pivots: &[Pivot], layer_of: &[usize]) -> Vec<(usize, Obstacle)> {
        let mut found = Vec::new();
        for (index, pivot) in pivots.iter().enumerate() {
            let [lowest, highest] = pivot.layers(layer_of);
            for (link, layer) in layer_of.iter().enumerate() {
                if self.pins[index][link] && (lowest..=highest).contains(layer) {
                    found.push((index, Obstacle::Link(link)));
                }
            }
            for (other, pivot) in pivots.iter().enumerate().skip(index + 1) {
                let [other_lowest, other_highest] = pivot.layers(layer_of);
                if self.pairs_of_pins[index][other]
                    && lowest.max(other_lowest) <= highest.min(other_highest)
                {
                    found.push((index, Obstacle::Pin(other)));
                }
            }
        }
        found
    }

    /// Puts each link into one of the layers above the frame. The links in one
    /// layer never touch. If there is no way for the pins as well, returns the
    /// stack with the fewest links in their way.
    fn stack(&self, pivots: &[Pivot]) -> Vec<usize> {
        let count = self.links.len();
        let mut best: Option<(usize, Vec<usize>)> = None;
        let mut tries = 0;
        for highest in 1..=count {
            let mut layers = Vec::with_capacity(count);
            self.fill(highest, pivots, &mut layers, &mut tries, &mut best);
            if best.as_ref().is_some_and(|(clashes, _)| *clashes == 0) || tries > MOST_TRIES {
                break;
            }
        }
        // A layer for each link always keeps the links apart.
        best.map_or_else(|| (1..=count).collect(), |(_, layers)| layers)
    }

    fn fill(
        &self,
        highest: usize,
        pivots: &[Pivot],
        layers: &mut Vec<usize>,
        tries: &mut usize,
        best: &mut Option<(usize, Vec<usize>)>,
    ) {
        *tries += 1;
        let is_done = best.as_ref().is_some_and(|(clashes, _)| *clashes == 0);
        if is_done || *tries > MOST_TRIES {
            return;
        }
        let link = layers.len();
        if link == self.links.len() {
            let clashes = self.of_pins(pivots, layers).len();
            if best.as_ref().is_none_or(|(fewest, _)| clashes < *fewest) {
                *best = Some((clashes, layers.clone()));
            }
            return;
        }
        for layer in 1..=highest {
            let is_free = layers
                .iter()
                .enumerate()
                .all(|(other, taken)| *taken != layer || !self.links[link][other]);
            if is_free {
                layers.push(layer);
                self.fill(highest, pivots, layers, tries, best);
                layers.pop();
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Obstacle {
    Link(usize),
    Pin(usize),
}

/// The shortest bars that hold all points together.
fn connected(points: &[Position]) -> Vec<[Position; 2]> {
    let Some((first, rest)) = points.split_first() else {
        return Vec::new();
    };
    let mut reached = vec![*first];
    let mut missing = rest.to_vec();
    let mut bars = Vec::new();
    while !missing.is_empty() {
        let mut nearest = (f64::INFINITY, *first, 0);
        for from in &reached {
            for (index, to) in missing.iter().enumerate() {
                let length = distance(*from, *to);
                if length < nearest.0 {
                    nearest = (length, *from, index);
                }
            }
        }
        let (_, from, index) = nearest;
        let to = missing.swap_remove(index);
        bars.push([from, to]);
        reached.push(to);
    }
    if bars.is_empty() {
        bars.push([*first, *first]);
    }
    bars
}

/// Makes names that SolidCraft can tell apart. It uses the colon itself.
fn distinct(names: impl Iterator<Item = String>, taken: &[&str]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for name in names {
        let name = name.replace(':', " ").trim().to_owned();
        let name = if name.is_empty() { "Part".into() } else { name };
        let is_taken = |name: &str| {
            let is_same = |other: &str| other.eq_ignore_ascii_case(name);
            taken.iter().any(|other| is_same(other)) || found.iter().any(|other| is_same(other))
        };
        let mut candidate = name.clone();
        let mut number = 2;
        while is_taken(&candidate) {
            candidate = format!("{name} {number}");
            number += 1;
        }
        found.push(candidate);
    }
    found
}

pub fn plan(source: &SolidSource, sizes: Sizes) -> Result<Plan> {
    sizes.check()?;
    let design = &source.design;
    ensure!(!design.links.is_empty(), "There are no links yet.");
    let pivots: Vec<_> = design
        .joints
        .iter()
        .enumerate()
        .map(|(index, joint)| Pivot {
            joint,
            index,
            links: design
                .links
                .iter()
                .enumerate()
                .filter_map(|(place, link)| link.joints.contains(&joint.id).then_some(place))
                .collect(),
        })
        .filter(|pivot| pivot.links.len() + usize::from(pivot.is_grounded()) > 1)
        .filter(|pivot| !pivot.links.is_empty())
        .collect();
    ensure!(
        pivots.iter().any(Pivot::is_grounded),
        "Fix a joint to the ground first, so that there is a frame."
    );
    ensure!(
        source
            .poses
            .iter()
            .all(|pose| pose.len() == design.joints.len())
            && source.travels.len() == design.joints.len()
            && source.limits.len() == design.joints.len()
            && source.thicknesses.len() == design.links.len(),
        "The simulator sent sizes of another mechanism."
    );

    let corners_at = |link: &SourceLink, pose: &[Position]| {
        let joints = design.joints.iter().zip(pose);
        let points: Vec<_> = joints
            .filter_map(|(joint, at)| link.joints.contains(&joint.id).then_some(*at))
            .collect();
        hull(&points)
    };
    let shapes: Vec<Vec<_>> = design
        .links
        .iter()
        .map(|link| {
            let poses = source.poses.iter();
            poses.map(|pose| corners_at(link, pose)).collect()
        })
        .collect();
    let clashes = Clashes::find(&shapes, &pivots, source, sizes);
    let layer_of = clashes.stack(&pivots);

    let first_pose: Vec<_> = design.joints.iter().map(|joint| joint.at).collect();
    let link_names = distinct(design.links.iter().map(|link| link.name.clone()), &[FRAME]);
    let mut parts = vec![frame(&pivots, source, sizes)];
    let links = design.links.iter().zip(&source.thicknesses);
    for (((link, thickness), name), layer) in links.zip(&link_names).zip(&layer_of) {
        let corners = corners_at(link, &first_pose);
        let bars = edges(&corners);
        parts.push(Part {
            name: name.clone(),
            layer: *layer,
            thickness: *thickness,
            plate: if corners.len() > 2 {
                corners
            } else {
                Vec::new()
            },
            bars,
            pins: Vec::new(),
            slots: Vec::new(),
        });
    }

    let part_names: Vec<_> = parts.iter().map(|part| part.name.as_str()).collect();
    let joint_names = distinct(
        pivots.iter().map(|pivot| pivot.joint.name.clone()),
        &part_names,
    );
    let mut joints = Vec::new();
    let mut motion = None;
    for (pivot, name) in pivots.iter().zip(&joint_names) {
        let at = pivot.joint.at;
        let [lowest, highest] = pivot.layers(&layer_of);
        for link in &pivot.links {
            // Two links at one joint are never in the same layer.
            if layer_of[*link] == highest {
                parts[link + 1].pins.push((at, lowest));
            } else {
                parts[link + 1].slots.push([at, at]);
            }
        }
        let mut held = pivot.links.iter().map(|link| link + 1);
        let (base, slides) = match pivot.joint.ground {
            Ground::Free => (held.next().unwrap_or(0), None),
            Ground::Fixed => (0, None),
            Ground::Slider { angle } => (0, Some(angle)),
        };
        let mut base = base;
        let mut slides = slides;
        // The limits are for the link that a motor turns, for the first link on
        // the ground, or else for the second link on the first one.
        let motor = pivot.joint.motor.as_ref();
        let driven = motor.and_then(|motor| {
            let mut links = pivot.links.iter();
            links.position(|link| design.links[*link].id == motor.link)
        });
        let limited = match pivot.joint.ground {
            Ground::Free => 0,
            Ground::Fixed => driven.unwrap_or(0),
            Ground::Slider { .. } => 1,
        };
        for (count, link) in held.enumerate() {
            let name = match count {
                0 => name.clone(),
                _ => format!("{name} ({})", parts[link].name),
            };
            let turns = pivot.joint.motor.as_ref();
            let turns = turns.filter(|motor| design.links[link - 1].id == motor.link);
            if let (Some(motor), Some([lowest, highest])) = (turns, source.motor_range) {
                let joint = joints.len();
                let keys = match &source.motor_angles {
                    Some(angles) => Some((0..).zip(angles.iter().copied()).collect()),
                    None => keys_for(lowest, highest, motor.speed),
                };
                motion = keys.map(|keys| Motion { joint, keys });
            }
            joints.push(PlannedJoint {
                name,
                parts: [base, link],
                at,
                slides: slides.take(),
                limits: source.limits[pivot.index].filter(|_| count == limited),
            });
            // Only the first link slides on the frame. The others turn on it.
            if matches!(pivot.joint.ground, Ground::Slider { .. }) && count == 0 {
                base = link;
            }
        }
    }

    let mut warnings: Vec<_> = clashes
        .of_pins(&pivots, &layer_of)
        .into_iter()
        .map(|(pivot, obstacle)| {
            let pin = &pivots[pivot].joint.name;
            match obstacle {
                Obstacle::Link(link) => {
                    format!("The pin at {pin} hits {}.", parts[link + 1].name)
                }
                Obstacle::Pin(other) => {
                    format!("The pins at {pin} and {} hit.", pivots[other].joint.name)
                }
            }
        })
        .collect();
    if source.motor_range.is_none() {
        warnings.push(
            "Without exactly one motor, only the first position was checked for parts that hit."
                .into(),
        );
    }
    Ok(Plan {
        parts,
        joints,
        motion,
        left_out: design
            .springs
            .iter()
            .map(|spring| spring.name.clone())
            .collect(),
        warnings,
        sizes,
    })
}

fn frame(pivots: &[Pivot], source: &SolidSource, sizes: Sizes) -> Part {
    let mut points: Vec<Position> = Vec::new();
    let mut guides = Vec::new();
    let mut slots = Vec::new();
    for pivot in pivots {
        let at = pivot.joint.at;
        match pivot.joint.ground {
            Ground::Free => {}
            Ground::Fixed => {
                points.push(at);
                slots.push([at, at]);
            }
            Ground::Slider { angle } => {
                let (sine, cosine) = angle.to_radians().sin_cos();
                let [mut lowest, mut highest] = source.travels[pivot.index].unwrap_or_default();
                if highest - lowest < 1e-6 {
                    // Nothing tells how far it slides, so it gets some room.
                    (lowest, highest) = (-sizes.width, sizes.width);
                }
                let along = |by: f64| [at[0] + cosine * by, at[1] + sine * by];
                let slot = [along(lowest - PASSING_ROOM), along(highest + PASSING_ROOM)];
                points.extend(slot);
                guides.push(slot);
                slots.push(slot);
            }
        }
    }
    points.dedup();
    let mut bars = connected(&points);
    bars.extend(guides);
    Part {
        name: FRAME.into(),
        layer: 0,
        thickness: sizes.frame_thickness,
        plate: Vec::new(),
        bars,
        pins: Vec::new(),
        slots,
    }
}

/// The motion of the motor: a whole turn, or there and back.
fn keys_for(lowest: f64, highest: f64, speed: f64) -> Option<Vec<(i32, f64)>> {
    if (highest - lowest).abs() < 1. {
        return None;
    }
    let direction = if speed < 0. { -1. } else { 1. };
    if (highest - lowest).abs() >= 360. {
        return Some(vec![(0, 0.), (TURN_STEPS, 360. * direction)]);
    }
    let (first, second) = if direction < 0. {
        (lowest, highest)
    } else {
        (highest, lowest)
    };
    let quarter = TURN_STEPS / 4;
    Some(vec![
        (0, 0.),
        (quarter, first),
        (quarter * 3, second),
        (quarter * 4, 0.),
    ])
}

fn command(name: &str, parameters: Value) -> Value {
    json!({ "command": name, "params": parameters })
}

impl Plan {
    /// Where a layer starts. Each layer is as thick as its thickest part.
    fn bottom(&self, layer: usize) -> f64 {
        let height = |layer: usize| {
            let parts = self.parts.iter().filter(|part| part.layer == layer);
            parts.map(|part| part.thickness).fold(0., f64::max)
        };
        (0..layer).map(|below| height(below) + LAYER_GAP).sum()
    }

    /// The commands that build the parts in SolidCraft and join them.
    pub fn commands(&self) -> Vec<Value> {
        let mut commands = Vec::new();
        for (index, part) in self.parts.iter().enumerate() {
            self.build(part, index == 0, &mut commands);
        }
        commands.push(command("component.activate", json!({ "component": 0 })));
        for joint in &self.joints {
            let [base, part] = joint
                .parts
                .map(|part| format!("{}:1", self.parts[part].name));
            let angle = joint.slides.unwrap_or(0.).to_radians();
            let kind = if joint.slides.is_some() {
                "pin_slot"
            } else {
                "revolute"
            };
            let at = json!({
                "point": [joint.at[0], joint.at[1], 0.],
                "z": [0., 0., 1.],
                "x": [angle.cos(), angle.sin(), 0.],
                "occurrence": part,
            });
            let parameters =
                json!({ "type": kind, "a": base, "b": part, "name": joint.name, "at": at });
            commands.push(command("joint.as_built", parameters));
            if let Some([lowest, highest]) = joint.limits {
                commands.push(command(
                    "joint.limits",
                    json!({ "joint": joint.name, "min": lowest, "max": highest }),
                ));
            }
        }
        if let Some(motion) = &self.motion {
            let points: Vec<_> = motion
                .keys
                .iter()
                .map(|(step, angle)| json!([step, angle]))
                .collect();
            let keys = json!([{ "joint": self.joints[motion.joint].name, "points": points }]);
            commands.push(command(
                "motion.study",
                json!({ "name": "Motor", "steps": TURN_STEPS, "keys": keys }),
            ));
        }
        commands
    }

    fn build(&self, part: &Part, is_frame: bool, commands: &mut Vec<Value>) {
        let sizes = self.sizes;
        let bottom = self.bottom(part.layer);
        commands.push(command(
            "component.create",
            json!({ "name": part.name, "parent": 0, "activate": true, "grounded": is_frame }),
        ));
        let mut has_body = false;
        let mut counts = BTreeMap::new();
        let mut extrude = |shape: &str, at: f64, height: f64, is_cut: bool, curves: Vec<Value>| {
            if curves.is_empty() {
                return;
            }
            // SolidCraft wants a different name for each step.
            let count = counts.entry(shape.to_owned()).or_insert(0);
            *count += 1;
            let name = match *count {
                1 => format!("{} {shape}", part.name),
                count => format!("{} {shape} {count}", part.name),
            };
            commands.push(command(
                "sketch.create",
                json!({ "plane": "XY", "offset": at, "name": name }),
            ));
            commands.extend(curves);
            commands.push(command("sketch.finish", json!({})));
            let mut parameters = json!({ "distance": height });
            parameters["operation"] = json!(match (is_cut, has_body) {
                (true, _) => "cut",
                (false, true) => "join",
                (false, false) => {
                    parameters["body_name"] = json!(part.name);
                    "new_body"
                }
            });
            has_body = true;
            commands.push(command("solid.extrude", parameters));
        };
        let plate = (!part.plate.is_empty()).then(|| {
            let points = json!({ "points": part.plate, "closed": true });
            command("sketch.line", points)
        });
        extrude(
            "Plate",
            bottom,
            part.thickness,
            false,
            plate.into_iter().collect(),
        );
        for bar in &part.bars {
            let curves = vec![slot(*bar, sizes.width)];
            extrude("Bar", bottom, part.thickness, false, curves);
        }
        for ends in &part.slots {
            let shape = if ends[0] == ends[1] { "Hole" } else { "Slot" };
            let curves = vec![slot(*ends, sizes.pin + PIN_CLEARANCE)];
            extrude(shape, bottom, part.thickness, true, curves);
        }
        for (at, lowest) in &part.pins {
            let start = self.bottom(*lowest);
            let height = bottom + part.thickness - start;
            extrude(
                "Pin",
                start,
                height,
                false,
                vec![slot([*at, *at], sizes.pin)],
            );
        }
    }
}

fn slot([from, to]: [Position; 2], width: f64) -> Value {
    if distance(from, to) < 1e-6 {
        let circle = json!({ "center": from, "radius": width / 2. });
        return command("sketch.circle.center", circle);
    }
    command(
        "sketch.slot.center_to_center",
        json!({ "p0": from, "p1": to, "width": width }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joint(id: u32, at: Position, ground: Ground) -> SourceJoint {
        SourceJoint {
            id,
            name: format!("J{id}"),
            at,
            ground,
            motor: None,
        }
    }

    fn source(joints: Vec<SourceJoint>, links: &[&[u32]]) -> SolidSource {
        let poses = vec![joints.iter().map(|joint| joint.at).collect()];
        SolidSource {
            travels: vec![None; joints.len()],
            motor_angles: None,
            limits: vec![None; joints.len()],
            thicknesses: vec![4.; links.len()],
            design: SourceDesign {
                joints,
                links: links
                    .iter()
                    .enumerate()
                    .map(|(index, joints)| SourceLink {
                        id: 100 + index as u32,
                        name: "Link".into(),
                        joints: joints.to_vec(),
                    })
                    .collect(),
                springs: Vec::new(),
            },
            poses,
            motor_range: None,
        }
    }

    fn layers(plan: &Plan) -> Vec<usize> {
        plan.parts.iter().map(|part| part.layer).collect()
    }

    #[test]
    fn test_measures_shapes() {
        let square = hull(&[[0., 0.], [4., 0.], [4., 4.], [0., 4.], [2., 2.], [2., 0.]]);
        assert_eq!(square.len(), 4);
        assert_eq!(distance_to_shape([2., 1.], &square), 0.);
        assert_eq!(distance_to_shape([7., 8.], &square), 5.);
        assert_eq!(distance_between(&square, &[[1., -5.], [1., 9.]]), 0.);
        assert_eq!(distance_between(&square, &[[6., -5.], [6., 9.]]), 2.);
        assert_eq!(distance_between(&[[0., 0.]], &[[3., 4.]]), 5.);
    }

    #[test]
    fn test_links_share_a_layer_if_they_never_touch() {
        let joints = || {
            vec![
                joint(1, [0., 0.], Ground::Fixed),
                joint(2, [0., 30.], Ground::Free),
                joint(3, [100., 30.], Ground::Free),
                joint(4, [100., 0.], Ground::Fixed),
            ]
        };
        let links: &[&[u32]] = &[&[1, 2], &[2, 3], &[3, 4]];
        let apart = plan(&source(joints(), links), Sizes::default()).unwrap();
        assert_eq!(layers(&apart), [0, 1, 2, 1]);
        let names: Vec<_> = apart.parts.iter().map(|part| part.name.as_str()).collect();
        assert_eq!(names, ["Frame", "Link", "Link 2", "Link 3"]);
        // Each pin is on the upper one of two links.
        let pins: Vec<_> = apart.parts.iter().map(|part| part.pins.len()).collect();
        assert_eq!(pins, [0, 1, 2, 1]);

        // Later, the last link lies over the first one.
        let mut moving = source(joints(), links);
        moving
            .poses
            .push(vec![[0., 0.], [0., 30.], [0., 10.], [100., 0.]]);
        let crossing = plan(&moving, Sizes::default()).unwrap();
        assert_ne!(crossing.parts[1].layer, crossing.parts[3].layer);
    }

    #[test]
    fn test_a_layer_is_as_thick_as_its_thickest_part() {
        let joints = vec![
            joint(1, [0., 0.], Ground::Fixed),
            joint(2, [0., 30.], Ground::Free),
            joint(3, [100., 30.], Ground::Free),
            joint(4, [100., 0.], Ground::Fixed),
        ];
        let mut source = source(joints, &[&[1, 2], &[2, 3], &[3, 4]]);
        source.thicknesses = vec![3., 5., 10.];
        let plan = plan(&source, Sizes::default()).unwrap();
        assert_eq!(layers(&plan), [0, 1, 2, 1]);
        assert_eq!([0, 1, 2].map(|layer| plan.bottom(layer)), [0., 4.5, 15.]);
    }

    #[test]
    fn test_a_pin_keeps_away_from_other_links() {
        // The pin at the end of the last link reaches down to the frame, so
        // the link that crosses that place has to be above it.
        let joints = vec![
            joint(1, [0., 0.], Ground::Fixed),
            joint(2, [100., 0.], Ground::Free),
            joint(3, [50., 0.], Ground::Fixed),
            joint(4, [50., 60.], Ground::Free),
        ];
        let plan = plan(&source(joints, &[&[1, 2], &[3, 4]]), Sizes::default()).unwrap();
        assert_eq!(layers(&plan), [0, 2, 1]);
        assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
    }

    #[test]
    fn test_says_why_there_are_no_parts() {
        let free = vec![
            joint(1, [0., 0.], Ground::Free),
            joint(2, [50., 0.], Ground::Free),
        ];
        let source = source(free, &[&[1, 2]]);
        let error = plan(&source, Sizes::default()).unwrap_err().to_string();
        assert!(error.contains("ground"), "{error}");
        let thick_pin = Sizes {
            pin: 13.,
            ..Sizes::default()
        };
        let error = plan(&source, thick_pin).unwrap_err().to_string();
        assert!(error.contains("15.4 mm wide"), "{error}");
    }

    #[test]
    fn test_the_motor_goes_round_or_there_and_back() {
        assert_eq!(keys_for(0., 360., -30.), Some(vec![(0, 0.), (72, -360.)]));
        let there_and_back = vec![(0, 0.), (18, 40.), (54, -20.), (72, 0.)];
        assert_eq!(keys_for(-20., 40., 60.), Some(there_and_back));
        assert_eq!(keys_for(0., 0., 60.), None);
    }
}
