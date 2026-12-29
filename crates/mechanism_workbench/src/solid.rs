//! Plans the solid parts that a mechanism becomes: flat plates in layers, so
//! that the links pass over each other, with pins through the joints.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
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
const CAM: &str = "Cam";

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
    #[serde(default)]
    wheels: Vec<SourceWheel>,
    #[serde(default)]
    cams: Vec<SourceCam>,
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
    #[serde(default)]
    gears: Vec<SourceGears>,
}

#[derive(Clone, Debug, Deserialize)]
struct SourceGears {
    id: u32,
    name: String,
    joints: [u32; 2],
    links: [Option<u32>; 2],
    teeth: [u32; 2],
}

/// A toothed wheel. The joint and the link are places in the design.
#[derive(Clone, Debug, Deserialize)]
struct SourceWheel {
    joint: usize,
    link: Option<usize>,
    is_ring: bool,
    gears: Vec<u32>,
    outline: Vec<Position>,
}

/// A cam with its roller. Joints and links are places in the design.
#[derive(Clone, Debug, Deserialize)]
struct SourceCam {
    name: String,
    joint: usize,
    link: usize,
    follower: usize,
    roller: f64,
    outline: Vec<Position>,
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
    pub gears: Vec<PlannedGears>,
    pub cams: Vec<PlannedCam>,
    /// What has no solid, and why.
    pub left_out: Vec<(String, &'static str)>,
    pub warnings: Vec<String>,
    /// How thick each layer is.
    heights: Vec<f64>,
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
    /// Each one goes from one layer up to another.
    slots: Vec<([Position; 2], [usize; 2])>,
    /// The edges of its toothed wheels, with their layers.
    wheels: Vec<(Vec<Position>, usize)>,
    /// The edges of its cams, which are smooth.
    cams: Vec<(Vec<Position>, usize)>,
    /// Rollers with their radius and the layer of their cam.
    rollers: Vec<(Position, f64, usize)>,
    /// Shafts between layers, with their radius.
    hubs: Vec<(Position, f64, [usize; 2])>,
}

/// Two joints that gears turn together. The first one turns the second one.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedGears {
    joints: [usize; 2],
    teeth: [u32; 2],
}

/// A joint whose cam moves another joint.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedCam {
    joints: [usize; 2],
    /// The part with the cam, and which of its cams it is.
    part: usize,
    edge: usize,
    /// The part with the roller.
    follower: usize,
    at: Position,
    roller: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlannedJoint {
    pub name: String,
    /// The places of the two parts in the plan.
    parts: [usize; 2],
    at: Position,
    /// The angle of the line on which it slides.
    slides: Option<f64>,
    /// Whether it also turns while it slides.
    is_slot: bool,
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

/// What an item covers of the plane at one moment.
struct Shape {
    corners: Vec<Position>,
    /// The middle of a wheel, a cam, or a roller, and how far it reaches.
    disc: Option<(Position, f64)>,
}

impl Shape {
    fn is_near_point(&self, point: Position, room: f64, sizes: Sizes) -> bool {
        distance_to_shape(point, &self.corners) < sizes.width / 2. + room
            || self
                .disc
                .is_some_and(|(center, radius)| distance(center, point) < radius + room)
    }

    /// Whether two items are too near for one layer. Mates are made to touch.
    fn is_near(&self, other: &Self, are_mates: bool, sizes: Sizes) -> bool {
        let is_disc_near = |disc: Option<(Position, f64)>, corners: &[Position]| {
            disc.is_some_and(|(center, radius)| {
                distance_to_shape(center, corners) < radius + sizes.width / 2. + PASSING_ROOM
            })
        };
        let are_discs_near = self
            .disc
            .zip(other.disc)
            .is_some_and(|(one, other)| distance(one.0, other.0) < one.1 + other.1 + PASSING_ROOM);
        distance_between(&self.corners, &other.corners) < sizes.width + PASSING_ROOM
            || is_disc_near(self.disc, &other.corners)
            || is_disc_near(other.disc, &self.corners)
            || !are_mates && are_discs_near
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Round {
    Wheel,
    Cam,
    Roller,
}

/// A wheel, a cam, or a roller of a link. It can be in another layer than the
/// link, and then a hub holds them together.
struct Body {
    round: Round,
    link: usize,
    /// The place in the design of the joint in its middle.
    joint: usize,
    outline: Vec<Position>,
    reach: f64,
    /// The radius of the hub.
    hub: f64,
}

impl Body {
    fn new(
        round: Round,
        link: usize,
        joint: usize,
        center: Position,
        outline: Vec<Position>,
        sizes: Sizes,
    ) -> Self {
        let radii = outline.iter().map(|at| distance(*at, center));
        let nearest = radii.clone().fold(f64::INFINITY, f64::min);
        Self {
            round,
            link,
            joint,
            reach: radii.fold(0., f64::max),
            hub: nearest.min(sizes.width / 2.),
            outline,
        }
    }
}

/// Something that gets a layer. The links come first, then the bodies.
struct Item {
    link: usize,
    /// The joint in the middle of a body, and the radius of its hub.
    body: Option<(usize, f64)>,
    /// One for each pose.
    shapes: Vec<Shape>,
}

/// Which parts would hit each other if they were in the same layer.
struct Clashes {
    items: Vec<Vec<bool>>,
    /// For each pivot, the items that come near its pin.
    pins: Vec<Vec<bool>>,
    /// For each pivot, the pivots whose pins come near its own.
    pairs_of_pins: Vec<Vec<bool>>,
    /// For each item, the items that come near its hub.
    hubs: Vec<Vec<bool>>,
    /// For each item, the pivots whose pins come near its hub.
    pins_at_hubs: Vec<Vec<bool>>,
    /// Bodies that touch, which have to be in one layer.
    mates: Vec<[usize; 2]>,
    /// The link of each item, and the joint in the middle of a body.
    owners: Vec<(usize, Option<usize>)>,
}

impl Clashes {
    /// Followers are joints whose pins may come near the cam with that place.
    fn find(
        items: &[Item],
        mates: Vec<[usize; 2]>,
        followers: &[(usize, usize)],
        pivots: &[Pivot],
        source: &SolidSource,
        sizes: Sizes,
    ) -> Self {
        let joint_of = |item: &Item| item.body.map(|(joint, _)| joint);
        let is_near = |one: usize, other: usize| {
            let are_mates = mates.contains(&[one, other]) || mates.contains(&[other, one]);
            let [first, second] = [&items[one], &items[other]];
            if one == other {
                return false;
            }
            if first.link == second.link {
                return joint_of(first).is_some() && joint_of(first) == joint_of(second);
            }
            let mut shapes = first.shapes.iter().zip(&second.shapes);
            shapes.any(|(one, other)| one.is_near(other, are_mates, sizes))
        };
        let places = |joint: usize| source.poses.iter().map(move |pose| pose[joint]);
        let near_pin = sizes.pin / 2. + PASSING_ROOM;
        let is_near_pin = |pivot: &Pivot, place: usize| {
            let item = &items[place];
            let is_own = pivot.links.contains(&item.link)
                && (item.body.is_none() || joint_of(item) == Some(pivot.index));
            let mut shapes = places(pivot.index).zip(&item.shapes);
            !is_own
                && !followers.contains(&(pivot.index, place))
                && shapes.any(|(pin, shape)| shape.is_near_point(pin, near_pin, sizes))
        };
        let are_pins_near = |one: &Pivot, other: &Pivot| {
            let mut both = places(one.index).zip(places(other.index));
            one.index != other.index
                && both.any(|(one, other)| distance(one, other) < sizes.pin + PASSING_ROOM)
        };
        let is_near_hub = |item: &Item, other: &Item| {
            item.link != other.link
                && item.body.is_some_and(|(joint, hub)| {
                    let mut shapes = places(joint).zip(&other.shapes);
                    shapes.any(|(at, shape)| shape.is_near_point(at, hub + PASSING_ROOM, sizes))
                })
        };
        let is_pin_near_hub = |item: &Item, pivot: &Pivot| {
            item.body.is_some_and(|(joint, hub)| {
                let mut both = places(joint).zip(places(pivot.index));
                joint != pivot.index
                    && both.any(|(one, other)| distance(one, other) < hub + near_pin)
            })
        };
        let count = items.len();
        Self {
            items: (0..count)
                .map(|one| (0..count).map(|other| is_near(one, other)).collect())
                .collect(),
            pins: pivots
                .iter()
                .map(|pivot| (0..count).map(|item| is_near_pin(pivot, item)).collect())
                .collect(),
            pairs_of_pins: pivots
                .iter()
                .map(|one| {
                    pivots
                        .iter()
                        .map(|other| are_pins_near(one, other))
                        .collect()
                })
                .collect(),
            hubs: items
                .iter()
                .map(|item| items.iter().map(|other| is_near_hub(item, other)).collect())
                .collect(),
            pins_at_hubs: items
                .iter()
                .map(|item| {
                    pivots
                        .iter()
                        .map(|pivot| is_pin_near_hub(item, pivot))
                        .collect()
                })
                .collect(),
            owners: items
                .iter()
                .map(|item| (item.link, joint_of(item)))
                .collect(),
            mates,
        }
    }

    /// What is in the way of the pins and the hubs, with the joint of each one.
    fn in_the_way(&self, pivots: &[Pivot], layer_of: &[usize]) -> Vec<(usize, Obstacle)> {
        let mut found = Vec::new();
        for (index, pivot) in pivots.iter().enumerate() {
            let [lowest, highest] = pivot.layers(layer_of);
            for (item, layer) in layer_of.iter().enumerate() {
                let (link, _) = self.owners[item];
                // The hole or the pin of a link goes through its own layer, and a
                // pin may join its own bodies.
                let is_own = pivot.links.contains(&link)
                    && (layer_of[link] == *layer || layer_of[link] == highest);
                if self.pins[index][item] && !is_own && (lowest..=highest).contains(layer) {
                    found.push((pivot.index, Obstacle::Pin(Hit::Item(item))));
                }
            }
            for (other, pivot_there) in pivots.iter().enumerate().skip(index + 1) {
                let [other_lowest, other_highest] = pivot_there.layers(layer_of);
                if self.pairs_of_pins[index][other]
                    && lowest.max(other_lowest) <= highest.min(other_highest)
                {
                    let hit = Hit::Pin(pivot_there.index);
                    found.push((pivot.index, Obstacle::Pin(hit)));
                }
            }
        }
        for (item, layer) in layer_of.iter().enumerate() {
            let (link, Some(joint)) = self.owners[item] else {
                continue;
            };
            let of_link = layer_of[link];
            let between = (of_link.min(*layer) + 1)..of_link.max(*layer);
            for (other, layer) in layer_of.iter().enumerate() {
                if self.hubs[item][other] && between.contains(layer) {
                    found.push((joint, Obstacle::Hub(Hit::Item(other))));
                }
            }
            for (pivot, is_near) in pivots.iter().zip(&self.pins_at_hubs[item]) {
                let [lowest, highest] = pivot.layers(layer_of);
                if *is_near
                    && between
                        .clone()
                        .any(|layer| (lowest..=highest).contains(&layer))
                {
                    found.push((joint, Obstacle::Hub(Hit::Pin(pivot.index))));
                }
            }
        }
        found
    }

    /// Puts each item into one of the layers above the frame. The items in one
    /// layer never touch. If there is no way for the pins as well, returns the
    /// stack with the fewest links in their way. Without gears there always is a
    /// stack: a layer for each link.
    fn stack(&self, pivots: &[Pivot]) -> Option<Vec<usize>> {
        let count = self.items.len();
        let mut best: Option<(usize, Vec<usize>)> = None;
        let mut tries = 0;
        for highest in 1..=count {
            let mut layers = Vec::with_capacity(count);
            tries = tries.min(MOST_TRIES / 2);
            self.fill(highest, pivots, &mut layers, &mut tries, &mut best);
            if best.as_ref().is_some_and(|(clashes, _)| *clashes == 0) || tries > MOST_TRIES {
                break;
            }
        }
        best.map(|(_, layers)| layers)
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
        let item = layers.len();
        if item == self.items.len() {
            let clashes = self.in_the_way(pivots, layers).len();
            if best.as_ref().is_none_or(|(fewest, _)| clashes < *fewest) {
                *best = Some((clashes, layers.clone()));
            }
            return;
        }
        for layer in 1..=highest {
            let is_free = layers.iter().enumerate().all(|(other, taken)| {
                let are_mates =
                    self.mates.contains(&[item, other]) || self.mates.contains(&[other, item]);
                (*taken == layer || !are_mates) && (*taken != layer || !self.items[item][other])
            });
            if is_free {
                layers.push(layer);
                self.fill(highest, pivots, layers, tries, best);
                layers.pop();
            }
        }
    }
}

/// What a pin or a hub hits.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Obstacle {
    Pin(Hit),
    Hub(Hit),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hit {
    Item(usize),
    /// The pin at a joint of the design.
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
    let link_of = |id: Option<u32>| design.links.iter().position(|link| Some(link.id) == id);
    let mates_of = |gears: &SourceGears| -> Option<[usize; 2]> {
        Some([link_of(gears.links[0])?, link_of(gears.links[1])?])
    };
    // Teeth only touch if both wheels are in one layer, so the gears whose links
    // are in the way there have no solid.
    let mut left_out: Vec<(String, &str)> = Vec::new();
    let mut geared: Vec<&SourceGears> = Vec::new();
    for gears in &design.gears {
        let is_ring = |wheel: &SourceWheel| wheel.is_ring && wheel.gears.contains(&gears.id);
        if source.wheels.iter().any(is_ring) {
            left_out.push((gears.name.clone(), "Ring gears have no solid part yet"));
        } else if mates_of(gears).is_none() {
            left_out.push((
                gears.name.clone(),
                "A wheel on the ground has no solid part yet",
            ));
        } else {
            geared.push(gears);
        }
    }
    let mut cams: Vec<&SourceCam> = source.cams.iter().collect();
    let planned = |geared: &[&SourceGears], cams: &[&SourceCam]| {
        let is_made =
            |wheel: &&SourceWheel| geared.iter().any(|gears| wheel.gears.contains(&gears.id));
        let wheels: Vec<_> = source.wheels.iter().filter(is_made).collect();
        let mut bodies = Vec::new();
        let mut mates = Vec::new();
        let mut followers = Vec::new();
        let count = design.links.len();
        for wheel in &wheels {
            if let Some(link) = wheel.link {
                let center = design.joints[wheel.joint].at;
                let outline = wheel.outline.clone();
                bodies.push(Body::new(
                    Round::Wheel,
                    link,
                    wheel.joint,
                    center,
                    outline,
                    sizes,
                ));
            }
        }
        for gears in geared {
            let has_teeth = |(_, wheel): &(usize, &&SourceWheel)| wheel.gears.contains(&gears.id);
            let places = wheels.iter().enumerate().filter(has_teeth);
            if let [one, other] = places.map(|(place, _)| count + place).collect::<Vec<_>>()[..] {
                mates.push([one, other]);
            }
        }
        for cam in cams {
            let id = design.joints[cam.follower].id;
            let mut links = design.links.iter();
            let lifted = links.position(|link| link.joints.contains(&id))?;
            let center = design.joints[cam.joint].at;
            let place = count + bodies.len();
            mates.push([place, place + 1]);
            if cam.roller >= sizes.pin / 2. {
                followers.push((cam.follower, place));
            }
            let outline = cam.outline.clone();
            bodies.push(Body::new(
                Round::Cam,
                cam.link,
                cam.joint,
                center,
                outline,
                sizes,
            ));
            bodies.push(Body {
                round: Round::Roller,
                link: lifted,
                joint: cam.follower,
                outline: Vec::new(),
                reach: cam.roller,
                hub: cam.roller.min(sizes.pin / 2.),
            });
        }
        let links = design.links.iter().enumerate().map(|(index, link)| Item {
            link: index,
            body: None,
            shapes: source
                .poses
                .iter()
                .map(|pose| Shape {
                    corners: corners_at(link, pose),
                    disc: None,
                })
                .collect(),
        });
        let rounds = bodies.iter().map(|body| Item {
            link: body.link,
            body: Some((body.joint, body.hub)),
            shapes: source
                .poses
                .iter()
                .map(|pose| Shape {
                    corners: Vec::new(),
                    disc: Some((pose[body.joint], body.reach)),
                })
                .collect(),
        });
        let items: Vec<_> = links.chain(rounds).collect();
        let clashes = Clashes::find(&items, mates, &followers, &pivots, source, sizes);
        let layer_of = clashes.stack(&pivots)?;
        Some((clashes, layer_of, bodies))
    };
    let (clashes, layer_of, bodies) = loop {
        if let Some(found) = planned(&geared, &cams) {
            break found;
        }
        let name = match geared.pop() {
            Some(gears) => gears.name.clone(),
            None => {
                let cam = cams.pop().context("The links cannot be put into layers.")?;
                cam.name.clone()
            }
        };
        left_out.push((name, "Other parts are in its way"));
    };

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
            wheels: Vec::new(),
            cams: Vec::new(),
            rollers: Vec::new(),
            hubs: Vec::new(),
        });
    }
    let body_layers = layer_of.iter().skip(design.links.len());
    for (body, layer) in bodies.iter().zip(body_layers.clone()) {
        let part = &mut parts[body.link + 1];
        let at = design.joints[body.joint].at;
        match body.round {
            Round::Wheel => part.wheels.push((body.outline.clone(), *layer)),
            Round::Cam => part.cams.push((body.outline.clone(), *layer)),
            Round::Roller => part.rollers.push((at, body.reach, *layer)),
        }
        if *layer != part.layer {
            let layers = [part.layer.min(*layer), part.layer.max(*layer)];
            part.hubs.push((at, body.hub, layers));
        }
    }
    let mut warnings = Vec::new();

    let part_names: Vec<_> = parts.iter().map(|part| part.name.as_str()).collect();
    let joint_names = distinct(
        pivots.iter().map(|pivot| pivot.joint.name.clone()),
        &part_names,
    );
    let mut joints: Vec<PlannedJoint> = Vec::new();
    let mut motion: Option<Motion> = None;
    for (pivot, name) in pivots.iter().zip(&joint_names) {
        let at = pivot.joint.at;
        let [lowest, highest] = pivot.layers(&layer_of);
        for link in &pivot.links {
            // Two links at one joint are never in the same layer.
            if layer_of[*link] == highest {
                parts[link + 1].pins.push((at, lowest));
            } else {
                let own = bodies.iter().zip(body_layers.clone());
                let own = own.filter(|(body, _)| body.link == *link && body.joint == pivot.index);
                let mut layers = [layer_of[*link]; 2];
                for (body, layer) in own {
                    layers = [layers[0].min(*layer), layers[1].max(*layer)];
                    if body.hub < (sizes.pin + PIN_CLEARANCE) / 2. + THINNEST_WALL {
                        warnings.push(format!(
                            "The wheel of {} at {} is too small for its pin.",
                            parts[link + 1].name,
                            pivot.joint.name
                        ));
                    }
                }
                parts[link + 1].slots.push(([at, at], layers));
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
            // Two sliders on one line keep a link from turning, so that the first
            // one is enough.
            let is_guided = |other: &PlannedJoint| {
                other.parts == [base, link] && is_same_line(other.slides.zip(slides), other.at, at)
            };
            if let Some(guide) = joints.iter_mut().find(|other| is_guided(other)) {
                guide.is_slot = false;
                if count == 0 {
                    base = link;
                }
                slides = None;
                continue;
            }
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
                is_slot: slides.is_some(),
                slides: slides.take(),
                limits: source.limits[pivot.index].filter(|_| count == limited),
            });
            // Only the first link slides on the frame. The others turn on it.
            if matches!(pivot.joint.ground, Ground::Slider { .. }) && count == 0 {
                base = link;
            }
        }
    }

    let mut planned_cams = Vec::new();
    let mut edges_of = vec![0; parts.len()];
    for cam in cams {
        let follower = design.joints[cam.follower].id;
        let mut links = design.links.iter();
        let Some(lifted) = links.position(|link| link.joints.contains(&follower)) else {
            continue;
        };
        let [turned, lifted] = [cam.link + 1, lifted + 1];
        let joint_of = |part: usize| joints.iter().position(|joint| joint.parts == [0, part]);
        let edge = edges_of[turned];
        edges_of[turned] += 1;
        let at = design.joints[cam.follower].at;
        match (joint_of(turned), joint_of(lifted)) {
            (Some(one), Some(other)) if !joints[other].is_slot => planned_cams.push(PlannedCam {
                joints: [one, other],
                part: turned,
                edge,
                follower: lifted,
                at,
                roller: cam.roller,
            }),
            _ => left_out.push((
                format!("The motion of {}", cam.name),
                "Its links have to be on the ground",
            )),
        }
    }

    // Each wheel turns the next one, away from the motor.
    let mut gears = Vec::new();
    let mut turned: Vec<_> = motion.iter().map(|motion| motion.joint).collect();
    let mut waiting = geared;
    while !waiting.is_empty() {
        let joints_of = |gears: &SourceGears| -> Option<[usize; 2]> {
            let ends = mates_of(gears)?.map(|link| link + 1);
            let centers = gears
                .joints
                .map(|id| design.joints.iter().find(|it| it.id == id));
            let joint = |side: usize| {
                let center = centers[side]?.at;
                joints
                    .iter()
                    .position(|joint| joint.parts[1] == ends[side] && joint.at == center)
            };
            let found = [joint(0)?, joint(1)?];
            let is_same_base = joints[found[0]].parts[0] == joints[found[1]].parts[0];
            is_same_base.then_some(found)
        };
        let is_next = |gears: &&SourceGears| {
            joints_of(gears).is_some_and(|ends| ends.iter().any(|end| turned.contains(end)))
        };
        let next = waiting.remove(waiting.iter().position(is_next).unwrap_or(0));
        let Some(mut ends) = joints_of(next) else {
            left_out.push((
                format!("The motion of {}", next.name),
                "Wheels on a moving link turn freely",
            ));
            continue;
        };
        let mut teeth = next.teeth;
        if turned.contains(&ends[1]) && !turned.contains(&ends[0]) {
            ends.reverse();
            teeth.reverse();
        }
        turned.extend(ends);
        gears.push(PlannedGears {
            joints: ends,
            teeth,
        });
    }

    let hits = clashes.in_the_way(&pivots, &layer_of);
    warnings.extend(hits.into_iter().map(|(joint, obstacle)| {
        let joint = &design.joints[joint].name;
        let name_of = |item: usize| {
            let (link, _) = clashes.owners[item];
            &parts[link + 1].name
        };
        match obstacle {
            Obstacle::Pin(Hit::Item(item)) => {
                format!("The pin at {joint} hits {}.", name_of(item))
            }
            Obstacle::Pin(Hit::Pin(other)) => {
                format!("The pins at {joint} and {} hit.", design.joints[other].name)
            }
            Obstacle::Hub(Hit::Item(item)) => {
                format!("The hub at {joint} hits {}.", name_of(item))
            }
            Obstacle::Hub(Hit::Pin(other)) => {
                format!(
                    "The hub at {joint} hits the pin at {}.",
                    design.joints[other].name
                )
            }
        }
    }));
    let owners = clashes
        .owners
        .iter()
        .map(|(link, _)| parts[link + 1].thickness);
    let mut heights = vec![sizes.frame_thickness];
    for (thickness, layer) in owners.zip(&layer_of) {
        if heights.len() <= *layer {
            heights.resize(layer + 1, 0.);
        }
        heights[*layer] = thickness.max(heights[*layer]);
    }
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
        gears,
        cams: planned_cams,
        heights,
        left_out: {
            let springs = design.springs.iter();
            let reason = "Springs have no solid part yet";
            let springs = springs.map(|spring| (spring.name.clone(), reason));
            springs.chain(left_out).collect()
        },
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
                slots.push(([at, at], [0, 0]));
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
                slots.push((slot, [0, 0]));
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
        wheels: Vec::new(),
        cams: Vec::new(),
        rollers: Vec::new(),
        hubs: Vec::new(),
    }
}

/// Whether two sliders with these angles are on one line.
fn is_same_line(angles: Option<(f64, f64)>, one: Position, other: Position) -> bool {
    let Some((angle, other_angle)) = angles else {
        return false;
    };
    let (sine, cosine) = angle.to_radians().sin_cos();
    let apart = (angle - other_angle).to_radians().sin();
    let [x, y] = minus(other, one);
    apart.abs() < 1e-9 && (cosine * y - sine * x).abs() < 1e-6
}

/// The motion of the motor: whole turns, or there and back.
fn keys_for(lowest: f64, highest: f64, speed: f64) -> Option<Vec<(i32, f64)>> {
    if (highest - lowest).abs() < 1. {
        return None;
    }
    let direction = if speed < 0. { -1. } else { 1. };
    if (highest - lowest).abs() >= 360. {
        let turns = ((highest - lowest) / 360.).round().abs();
        let steps = TURN_STEPS * turns as i32;
        return Some(vec![(0, 0.), (steps, 360. * turns * direction)]);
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
        (0..layer).map(|below| self.height(below) + LAYER_GAP).sum()
    }

    fn height(&self, layer: usize) -> f64 {
        self.heights.get(layer).copied().unwrap_or(0.)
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
            let along = [angle.cos(), angle.sin(), 0.];
            let up = [0., 0., 1.];
            // A plain slider moves along its axis, and a slot across it.
            let (kind, axis, across) = match joint.slides {
                Some(_) if joint.is_slot => ("pin_slot", up, along),
                Some(_) => ("slider", along, up),
                None => ("revolute", up, along),
            };
            let at = json!({
                "point": [joint.at[0], joint.at[1], 0.],
                "z": axis,
                "x": across,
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
        for gears in &self.gears {
            let [one, other] = gears.joints.map(|joint| &self.joints[joint].name);
            let [teeth, other_teeth] = gears.teeth;
            commands.push(command(
                "joint.gear",
                json!({ "a": one, "b": other, "ra": teeth, "rb": other_teeth }),
            ));
        }
        for cam in &self.cams {
            let [one, other] = cam.joints.map(|joint| &self.joints[joint].name);
            let tip = json!({
                "point": [cam.at[0], cam.at[1], 0.],
                "z": [0., 0., 1.],
                "occurrence": format!("{}:1", self.parts[cam.follower].name),
            });
            commands.push(command(
                "joint.cam",
                json!({
                    "a": one,
                    "b": other,
                    "profile": { "sketch": sketch_name(&self.parts[cam.part], CAM, cam.edge + 1) },
                    "follower": "roller",
                    "radius": cam.roller,
                    "tip": tip,
                }),
            ));
        }
        if let Some(motion) = &self.motion {
            let steps = motion.keys.last().map_or(TURN_STEPS, |(step, _)| *step);
            let points: Vec<_> = motion
                .keys
                .iter()
                .map(|(step, angle)| json!([step, angle]))
                .collect();
            let keys = json!([{ "joint": self.joints[motion.joint].name, "points": points }]);
            commands.push(command(
                "motion.study",
                json!({ "name": "Motor", "steps": steps, "keys": keys }),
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
            let name = sketch_name(part, shape, *count);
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
        for (outline, layer) in &part.wheels {
            let points = json!({ "points": outline, "closed": true });
            let curves = vec![command("sketch.line", points)];
            extrude("Gear", self.bottom(*layer), part.thickness, false, curves);
        }
        for (outline, layer) in &part.cams {
            let points = json!({ "points": outline, "periodic": true });
            let curves = vec![command("sketch.spline.fit_point", points)];
            extrude(CAM, self.bottom(*layer), part.thickness, false, curves);
        }
        for (at, radius, layer) in &part.rollers {
            let curves = vec![slot([*at, *at], radius * 2.)];
            extrude("Roller", self.bottom(*layer), part.thickness, false, curves);
        }
        for (at, radius, [lowest, highest]) in &part.hubs {
            let start = self.bottom(*lowest);
            let height = self.bottom(*highest) + part.thickness - start;
            let curves = vec![slot([*at, *at], radius * 2.)];
            extrude("Hub", start, height, false, curves);
        }
        for (ends, [lowest, highest]) in &part.slots {
            let shape = if ends[0] == ends[1] { "Hole" } else { "Slot" };
            let curves = vec![slot(*ends, sizes.pin + PIN_CLEARANCE)];
            let start = self.bottom(*lowest);
            let height = self.bottom(*highest) + part.thickness - start;
            extrude(shape, start, height, true, curves);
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

/// The name of the sketch for a shape of a part, which counts from 1.
fn sketch_name(part: &Part, shape: &str, count: usize) -> String {
    match count {
        1 => format!("{} {shape}", part.name),
        count => format!("{} {shape} {count}", part.name),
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
            wheels: Vec::new(),
            cams: Vec::new(),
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
                gears: Vec::new(),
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
        assert_eq!(keys_for(0., 720., 30.), Some(vec![(0, 0.), (144, 720.)]));
        let there_and_back = vec![(0, 0.), (18, 40.), (54, -20.), (72, 0.)];
        assert_eq!(keys_for(-20., 40., 60.), Some(there_and_back));
        assert_eq!(keys_for(0., 0., 60.), None);
    }
}
