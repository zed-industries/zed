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
/// The least material around the teeth of a ring gear.
const RING_WALL: f64 = 6.;
/// The directions of the spokes that hold a ring gear, in degrees.
const SPOKES: [f64; 3] = [90., 210., 330.];
/// How far a turn may be from a fixed share of the motor's, in degrees.
const SAME_TURN: f64 = 0.1;
/// What holds the wheels that are on the ground, in place of a link.
const GROUND: usize = usize::MAX;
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
    #[serde(default)]
    racks: Vec<SourceRack>,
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
    #[serde(default)]
    is_internal: bool,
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

/// A bar with teeth. Links are places in the design.
#[derive(Clone, Debug, Deserialize)]
struct SourceRack {
    id: u32,
    name: String,
    link: usize,
    bar: usize,
    /// How the bar moves when the wheel turns once.
    travel: Position,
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
    pub links: Vec<PlannedLink>,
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
    /// The edges of its racks, with their layers.
    racks: Vec<(Vec<Position>, usize)>,
    /// What holds its racks in another layer: edges between two layers.
    webs: Vec<(Vec<Position>, [usize; 2])>,
    rings: Vec<Ring>,
}

impl Part {
    fn new(name: String, layer: usize, thickness: f64) -> Self {
        Self {
            name,
            layer,
            thickness,
            plate: Vec::new(),
            bars: Vec::new(),
            pins: Vec::new(),
            slots: Vec::new(),
            wheels: Vec::new(),
            cams: Vec::new(),
            rollers: Vec::new(),
            hubs: Vec::new(),
            racks: Vec::new(),
            webs: Vec::new(),
            rings: Vec::new(),
        }
    }
}

/// A gear whose teeth look inward. Posts hold it on the spokes of its part.
#[derive(Clone, Debug, PartialEq)]
pub struct Ring {
    center: Position,
    /// The edge of the opening.
    outline: Vec<Position>,
    layer: usize,
    rim: f64,
}

/// How far a ring gear reaches, from the edge of its opening.
struct RingSize {
    opening: f64,
    /// The circle on which its posts are.
    posts: f64,
    post: f64,
    rim: f64,
}

impl RingSize {
    fn of(outline: &[Position], center: Position) -> Self {
        let radii = outline.iter().map(|at| distance(*at, center));
        let root = radii.clone().fold(0., f64::max);
        Self {
            opening: radii.fold(f64::INFINITY, f64::min),
            posts: root + RING_WALL / 2.,
            post: RING_WALL / 2. - THINNEST_WALL / 2.,
            rim: root + RING_WALL,
        }
    }

    fn spokes(&self, center: Position) -> [Position; 3] {
        SPOKES.map(|angle| {
            let (sine, cosine) = angle.to_radians().sin_cos();
            [
                center[0] + self.posts * cosine,
                center[1] + self.posts * sine,
            ]
        })
    }
}

/// Two joints that gears turn together. The first one turns the second one.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedGears {
    joints: [usize; 2],
    teeth: [u32; 2],
    is_internal: bool,
}

/// A joint that moves by a fixed share of another one.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedLink {
    joints: [usize; 2],
    /// In degrees or millimetres for each degree.
    ratio: f64,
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
#[derive(Clone, Default)]
struct Shape {
    /// The corners of an area without dents, or the ends of a bar.
    corners: Vec<Position>,
    /// How far it reaches around the corners.
    margin: f64,
    /// A disc with its middle, the radius of its opening, and its own radius.
    disc: Option<(Position, f64, f64)>,
}

impl Shape {
    fn disc(center: Position, radius: f64) -> Self {
        Self::ring(center, 0., radius)
    }

    fn ring(center: Position, opening: f64, radius: f64) -> Self {
        Self {
            disc: Some((center, opening, radius)),
            ..Self::default()
        }
    }

    /// Whether another shape is closer than the room that both need.
    fn is_near(&self, other: &Self, room: f64) -> bool {
        self.is_disc_near(other, room)
            || other.is_disc_near(self, room)
            || self.are_discs_near(other, room)
            || distance_between(&self.corners, &other.corners) < self.margin + other.margin + room
    }

    fn are_discs_near(&self, other: &Self, room: f64) -> bool {
        self.disc.zip(other.disc).is_some_and(|(one, two)| {
            let apart = distance(one.0, two.0);
            let is_inside = apart + one.2 + room <= two.1 || apart + two.2 + room <= one.1;
            !is_inside && apart < one.2 + two.2 + room
        })
    }

    fn is_disc_near(&self, other: &Self, room: f64) -> bool {
        let Some((center, opening, radius)) = self.disc else {
            return false;
        };
        let far = other.corners.iter().map(|corner| distance(*corner, center));
        let reaches = far.fold(0., f64::max) + other.margin + room;
        reaches > opening
            && distance_to_shape(center, &other.corners) < radius + other.margin + room
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Round {
    Wheel,
    Ring,
    Cam,
    Roller,
    Rack,
}

/// A wheel, a cam, or a roller of a link. It can be in another layer than the
/// link, and then a hub holds them together.
struct Body {
    round: Round,
    /// The place of its link, or `GROUND`.
    link: usize,
    /// The place in the design of the joint in its middle. A rack has none.
    joint: Option<usize>,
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
            joint: Some(joint),
            reach: radii.fold(0., f64::max),
            hub: nearest.min(sizes.width / 2.),
            outline,
        }
    }

    /// What it covers itself, and what its way to its link covers.
    fn shapes(&self, first: Position, center: Position, moved: &Moved) -> [Shape; 2] {
        match self.round {
            Round::Ring => {
                let size = RingSize::of(&self.outline, first);
                let posts = [size.posts - size.post, size.posts + size.post];
                [
                    Shape::ring(center, size.opening, size.rim),
                    Shape::ring(center, posts[0], posts[1]),
                ]
            }
            Round::Rack => {
                [hull(&self.outline), hull(&web_of(&self.outline))].map(|corners| Shape {
                    corners: corners.into_iter().map(|at| moved.place(at)).collect(),
                    ..Shape::default()
                })
            }
            Round::Wheel | Round::Cam | Round::Roller => {
                [self.reach, self.hub].map(|radius| Shape::disc(center, radius))
            }
        }
    }
}

/// The solid part of a rack, behind its teeth. The simulator starts and ends
/// the outline with its corners.
fn web_of(outline: &[Position]) -> Vec<Position> {
    match outline {
        [back, front, .., other_front, other_back] => {
            vec![*back, *front, *other_front, *other_back]
        }
        _ => outline.to_vec(),
    }
}

/// How a link has moved from its first position.
struct Moved {
    from: Position,
    to: Position,
    turn: f64,
}

impl Moved {
    /// From the first two joints of a link.
    fn of(joints: &[usize], start: &[Position], pose: &[Position]) -> Self {
        let [Some(&one), other] = [joints.first(), joints.get(1)] else {
            return Self {
                from: [0.; 2],
                to: [0.; 2],
                turn: 0.,
            };
        };
        let direction = |pose: &[Position]| {
            let [x, y] = other.map_or([1., 0.], |other| minus(pose[*other], pose[one]));
            y.atan2(x)
        };
        Self {
            from: start[one],
            to: pose[one],
            turn: direction(pose) - direction(start),
        }
    }

    fn place(&self, at: Position) -> Position {
        let [x, y] = minus(at, self.from);
        let (sine, cosine) = self.turn.sin_cos();
        [
            self.to[0] + x * cosine - y * sine,
            self.to[1] + x * sine + y * cosine,
        ]
    }
}

/// Something that gets a layer. The links come first, then the bodies.
struct Item {
    link: usize,
    /// What it is, and the joint in its middle, if it is not a link.
    body: Option<(Round, Option<usize>)>,
    /// One for each pose.
    shapes: Vec<Shape>,
    /// What holds a body on its link if it is in another layer.
    holds: Vec<Shape>,
}

impl Item {
    fn joint(&self) -> Option<usize> {
        self.body?.1
    }

    fn is(&self, round: Round) -> bool {
        self.body.is_some_and(|(own, _)| own == round)
    }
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
    /// The link of each item, and for a body the joint that tells where it is.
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
        let is_near = |one: usize, other: usize| {
            let are_mates = mates.contains(&[one, other]) || mates.contains(&[other, one]);
            let [first, second] = [&items[one], &items[other]];
            if one == other || are_mates {
                return false;
            }
            if first.link == second.link {
                // The spokes of a ring gear and its opening are at one place.
                let is_ring_of =
                    |one: &Item, other: &Item| one.is(Round::Ring) && other.body.is_none();
                return first.joint().is_some() && first.joint() == second.joint()
                    || is_ring_of(first, second)
                    || is_ring_of(second, first);
            }
            let mut shapes = first.shapes.iter().zip(&second.shapes);
            shapes.any(|(one, other)| one.is_near(other, PASSING_ROOM))
        };
        let places = |joint: usize| source.poses.iter().map(move |pose| pose[joint]);
        let pin_at = |at: Position| Shape::disc(at, sizes.pin / 2.);
        let is_near_pin = |pivot: &Pivot, place: usize| {
            let item = &items[place];
            let is_centered = item.joint() == Some(pivot.index) && !item.is(Round::Ring);
            let is_own = match item.link {
                GROUND => is_centered && pivot.is_grounded(),
                link => {
                    let is_on = item.body.is_none() || is_centered || item.is(Round::Rack);
                    is_on && pivot.links.contains(&link)
                }
            };
            let mut shapes = places(pivot.index).zip(&item.shapes);
            !is_own
                && !followers.contains(&(pivot.index, place))
                && shapes.any(|(pin, shape)| shape.is_near(&pin_at(pin), PASSING_ROOM))
        };
        let are_pins_near = |one: &Pivot, other: &Pivot| {
            let mut both = places(one.index).zip(places(other.index));
            one.index != other.index
                && both.any(|(one, other)| distance(one, other) < sizes.pin + PASSING_ROOM)
        };
        let is_near_hub = |item: &Item, other: &Item| {
            let mut shapes = item.holds.iter().zip(&other.shapes);
            item.link != other.link && shapes.any(|(hold, shape)| hold.is_near(shape, PASSING_ROOM))
        };
        let is_pin_near_hub = |item: &Item, pivot: &Pivot| {
            let mut shapes = item.holds.iter().zip(places(pivot.index));
            let is_own = item.joint() == Some(pivot.index)
                || item.is(Round::Rack) && pivot.links.contains(&item.link);
            !is_own && shapes.any(|(hold, pin)| hold.is_near(&pin_at(pin), PASSING_ROOM))
        };
        // A rack has no joint in its middle, so messages name one at its end.
        let place_of = |item: &Item| {
            let ends = || pivots.iter().find(|pivot| pivot.links.contains(&item.link));
            item.body?;
            item.joint().or_else(|| Some(ends()?.index))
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
                .map(|item| (item.link, place_of(item)))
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
            let of_link = layer_of.get(link).copied().unwrap_or(0);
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
    // Teeth only touch if both wheels are in one layer, so the gears whose links
    // are in the way there have no solid.
    let mut left_out: Vec<(String, &str)> = Vec::new();
    let mut geared: Vec<&SourceGears> = design.gears.iter().collect();
    let mut racks: Vec<&SourceRack> = source.racks.iter().collect();
    let mut cams: Vec<&SourceCam> = source.cams.iter().collect();
    let first_pose: Vec<_> = design.joints.iter().map(|joint| joint.at).collect();
    let planned = |geared: &[&SourceGears], racks: &[&SourceRack], cams: &[&SourceCam]| {
        let is_made = |wheel: &&SourceWheel| {
            let gears = geared.iter().map(|gears| gears.id);
            let mut ids = gears.chain(racks.iter().map(|rack| rack.id));
            ids.any(|id| wheel.gears.contains(&id))
        };
        let wheels: Vec<_> = source.wheels.iter().filter(is_made).collect();
        let mut bodies = Vec::new();
        let mut mates = Vec::new();
        let mut followers = Vec::new();
        let count = design.links.len();
        for wheel in &wheels {
            let round = if wheel.is_ring {
                Round::Ring
            } else {
                Round::Wheel
            };
            bodies.push(Body::new(
                round,
                wheel.link.unwrap_or(GROUND),
                wheel.joint,
                design.joints[wheel.joint].at,
                wheel.outline.clone(),
                sizes,
            ));
        }
        for gears in geared {
            let has_teeth = |(_, wheel): &(usize, &&SourceWheel)| wheel.gears.contains(&gears.id);
            let places = wheels.iter().enumerate().filter(has_teeth);
            if let [one, other] = places.map(|(place, _)| count + place).collect::<Vec<_>>()[..] {
                mates.push([one, other]);
            }
        }
        for rack in racks {
            let wheel = wheels.iter().position(|it| it.gears.contains(&rack.id))?;
            mates.push([count + wheel, count + bodies.len()]);
            bodies.push(Body {
                round: Round::Rack,
                link: rack.bar,
                joint: None,
                outline: rack.outline.clone(),
                reach: 0.,
                hub: 0.,
            });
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
                joint: Some(cam.follower),
                outline: Vec::new(),
                reach: cam.roller,
                hub: cam.roller.min(sizes.pin / 2.),
            });
        }
        let links = design.links.iter().enumerate().map(|(index, link)| {
            // The spokes that hold a ring gear reach as far as its rim.
            let mut rings = bodies
                .iter()
                .filter(|body| body.round == Round::Ring && body.link == index);
            let ring = rings.next().and_then(|body| {
                let joint = body.joint?;
                Some((joint, RingSize::of(&body.outline, first_pose[joint]).rim))
            });
            let shapes = source.poses.iter().map(|pose| Shape {
                corners: corners_at(link, pose),
                margin: sizes.width / 2.,
                disc: ring.map(|(joint, rim)| (pose[joint], 0., rim)),
            });
            Item {
                link: index,
                body: None,
                shapes: shapes.collect(),
                holds: Vec::new(),
            }
        });
        let rounds = bodies.iter().map(|body| {
            let joints = design.links.get(body.link).map(|link| {
                let joints = design.joints.iter().enumerate();
                let own = joints.filter(|(_, joint)| link.joints.contains(&joint.id));
                own.map(|(index, _)| index).collect::<Vec<_>>()
            });
            let joints = joints.unwrap_or_default();
            let both = source.poses.iter().map(|pose| {
                let moved = Moved::of(&joints, &first_pose, pose);
                let [first, center] =
                    [&first_pose, pose].map(|pose| body.joint.map_or([0.; 2], |joint| pose[joint]));
                body.shapes(first, center, &moved)
            });
            let (shapes, holds) = both.map(|[shape, hold]| (shape, hold)).unzip();
            Item {
                link: body.link,
                body: Some((body.round, body.joint)),
                shapes,
                holds,
            }
        });
        let items: Vec<_> = links.chain(rounds).collect();
        let clashes = Clashes::find(&items, mates, &followers, &pivots, source, sizes);
        let layer_of = clashes.stack(&pivots)?;
        Some((clashes, layer_of, bodies))
    };
    let (clashes, layer_of, bodies) = loop {
        if let Some(found) = planned(&geared, &racks, &cams) {
            break found;
        }
        let name = if let Some(gears) = geared.pop() {
            gears.name.clone()
        } else if let Some(rack) = racks.pop() {
            rack.name.clone()
        } else {
            let cam = cams.pop().context("The links cannot be put into layers.")?;
            cam.name.clone()
        };
        left_out.push((name, "Other parts are in its way"));
    };

    let link_names = distinct(design.links.iter().map(|link| link.name.clone()), &[FRAME]);
    let on_ground = bodies.iter().filter(|body| body.link == GROUND);
    let on_ground = on_ground.filter_map(|body| Some(first_pose[body.joint?]));
    let mut parts = vec![frame(&pivots, source, on_ground, sizes)];
    let links = design.links.iter().zip(&source.thicknesses);
    for (((link, thickness), name), layer) in links.zip(&link_names).zip(&layer_of) {
        let corners = corners_at(link, &first_pose);
        let bars = edges(&corners);
        parts.push(Part {
            plate: if corners.len() > 2 {
                corners
            } else {
                Vec::new()
            },
            bars,
            ..Part::new(name.clone(), *layer, *thickness)
        });
    }
    let body_layers = layer_of.iter().skip(design.links.len());
    for (body, layer) in bodies.iter().zip(body_layers.clone()) {
        let part = &mut parts[part_of(body.link)];
        let layers = [part.layer.min(*layer), part.layer.max(*layer)];
        let is_apart = *layer != part.layer;
        let outline = body.outline.clone();
        let Some(at) = body.joint.map(|joint| first_pose[joint]) else {
            if is_apart {
                part.webs.push((web_of(&outline), layers));
            }
            part.racks.push((outline, *layer));
            continue;
        };
        match body.round {
            Round::Ring => {
                let size = RingSize::of(&outline, at);
                let spokes = size.spokes(at);
                part.bars.extend(spokes.map(|end| [at, end]));
                if is_apart {
                    part.hubs.extend(spokes.map(|end| (end, size.post, layers)));
                }
                part.rings.push(Ring {
                    center: at,
                    outline,
                    layer: *layer,
                    rim: size.rim,
                });
                continue;
            }
            Round::Wheel | Round::Rack => part.wheels.push((outline, *layer)),
            Round::Cam => part.cams.push((outline, *layer)),
            Round::Roller => part.rollers.push((at, body.reach, *layer)),
        }
        if body.link == GROUND {
            // The pin of another link goes through the wheel to the frame.
            let holes = part.slots.iter_mut().filter(|(ends, _)| *ends == [at, at]);
            holes.for_each(|(_, layers)| layers[1] = layers[1].max(*layer));
        }
        if is_apart {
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
                let own = own.filter(|(body, _)| {
                    let is_there = body.joint == Some(pivot.index) && body.round != Round::Ring;
                    is_there && body.link == *link
                });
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
        let [turned, lifted] = [cam.link, lifted].map(part_of);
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
    let mut linked = Vec::new();
    let motor = turned.first().copied();
    let turns = Turns::of(source, &first_pose);
    let mut waiting = geared;
    while !waiting.is_empty() {
        let ends_of = |gears: &SourceGears| gears.links.map(|id| link_of(id).map_or(0, part_of));
        let joints_of = |gears: &SourceGears| -> Option<[usize; 2]> {
            let ends = ends_of(gears);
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
            // A wheel that also goes around another one follows the motor
            // itself, as do the links that carry it.
            let wheels = ends_of(next);
            let carriers = joints
                .iter()
                .filter(|joint| wheels.contains(&joint.parts[1]));
            let carriers: Vec<_> = carriers.map(|joint| joint.parts[0]).collect();
            let mut is_missing = false;
            for (index, joint) in joints.iter().enumerate() {
                let is_involved = [&wheels[..], &carriers].concat().contains(&joint.parts[1]);
                if !is_involved || joint.slides.is_some() || turned.contains(&index) {
                    continue;
                }
                let ratio = motor.and_then(|motor| turns.ratio(&joints[motor], joint));
                match motor.zip(ratio) {
                    Some((motor, ratio)) => {
                        turned.push(index);
                        linked.push(PlannedLink {
                            joints: [motor, index],
                            ratio,
                        });
                    }
                    None => is_missing = true,
                }
            }
            if is_missing {
                left_out.push((
                    format!("The motion of {}", next.name),
                    "Its wheels turn freely, as they do not follow one motor",
                ));
            }
            continue;
        };
        let mut teeth = next.teeth;
        match ends.map(|end| turned.contains(&end)) {
            [true, true] => continue,
            [false, true] => {
                ends.reverse();
                teeth.reverse();
            }
            _ => {}
        }
        turned.extend(ends);
        gears.push(PlannedGears {
            joints: ends,
            teeth,
            is_internal: next.is_internal,
        });
    }
    for rack in racks {
        let joint_of = |link: usize, slides: bool| {
            joints.iter().position(|joint| {
                joint.parts == [0, part_of(link)] && joint.slides.is_some() == slides
            })
        };
        let ends = joint_of(rack.link, false).zip(joint_of(rack.bar, true));
        let Some((wheel, bar)) = ends else {
            left_out.push((
                format!("The motion of {}", rack.name),
                "Its wheel rolls and turns freely",
            ));
            continue;
        };
        let (sine, cosine) = joints[bar].slides.unwrap_or(0.).to_radians().sin_cos();
        linked.push(PlannedLink {
            joints: [wheel, bar],
            ratio: (rack.travel[0] * cosine + rack.travel[1] * sine) / 360.,
        });
    }

    let hits = clashes.in_the_way(&pivots, &layer_of);
    warnings.extend(hits.into_iter().map(|(joint, obstacle)| {
        let joint = &design.joints[joint].name;
        let name_of = |item: usize| {
            let (link, _) = clashes.owners[item];
            &parts[part_of(link)].name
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
        .map(|(link, _)| parts[part_of(*link)].thickness);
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
        links: linked,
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

/// The place of a link in the plan.
fn part_of(link: usize) -> usize {
    if link == GROUND { 0 } else { link + 1 }
}

/// How far each part has turned in each pose, in degrees.
struct Turns(Vec<Vec<f64>>);

impl Turns {
    fn of(source: &SolidSource, start: &[Position]) -> Self {
        let joints_of = |link: &SourceLink| {
            let joints = source.design.joints.iter().enumerate();
            let own = joints.filter(|(_, joint)| link.joints.contains(&joint.id));
            own.map(|(index, _)| index).collect::<Vec<_>>()
        };
        let turns = source.design.links.iter().map(|link| {
            let joints = joints_of(link);
            let mut last = 0.;
            let turns = source.poses.iter().map(|pose| {
                let turn = Moved::of(&joints, start, pose).turn.to_degrees();
                last = turn - 360. * ((turn - last) / 360.).round();
                last
            });
            turns.collect()
        });
        Self(
            std::iter::once(vec![0.; source.poses.len()])
                .chain(turns)
                .collect(),
        )
    }

    /// How much a joint turns for each degree of another one, if that is always
    /// the same.
    fn ratio(&self, motor: &PlannedJoint, joint: &PlannedJoint) -> Option<f64> {
        let turns = |joint: &PlannedJoint| -> Vec<f64> {
            let [base, part] = joint.parts.map(|part| &self.0[part]);
            let turns: Vec<_> = part.iter().zip(base).map(|(one, two)| one - two).collect();
            let first = turns.first().copied().unwrap_or(0.);
            turns.into_iter().map(|turn| turn - first).collect()
        };
        let [motor, joint] = [motor, joint].map(turns);
        let whole = motor.last().filter(|turn| turn.abs() > 1.)?;
        let ratio = joint.last()? / whole;
        let mut both = motor.iter().zip(&joint);
        both.all(|(motor, joint)| (motor * ratio - joint).abs() < SAME_TURN)
            .then_some(ratio)
    }
}

fn frame(
    pivots: &[Pivot],
    source: &SolidSource,
    wheels: impl Iterator<Item = Position>,
    sizes: Sizes,
) -> Part {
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
    for center in wheels {
        if !points.contains(&center) {
            points.push(center);
        }
    }
    points.dedup();
    let mut bars = connected(&points);
    bars.extend(guides);
    Part {
        bars,
        slots,
        ..Part::new(FRAME.into(), 0, sizes.frame_thickness)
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
                json!({
                    "a": one,
                    "b": other,
                    "ra": teeth,
                    "rb": other_teeth,
                    "internal": gears.is_internal,
                }),
            ));
        }
        for link in &self.links {
            let [one, other] = link.joints.map(|joint| &self.joints[joint].name);
            commands.push(command(
                "joint.motion_link",
                json!({ "a": one, "b": other, "ratio": link.ratio }),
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
        let edge = |outline: &[Position]| {
            let points = json!({ "points": outline, "closed": true });
            vec![command("sketch.line", points)]
        };
        for ring in &part.rings {
            let bottom = self.bottom(ring.layer);
            let disc = vec![slot([ring.center; 2], ring.rim * 2.)];
            extrude("Ring", bottom, part.thickness, false, disc);
            let opening = edge(&ring.outline);
            extrude("Ring Teeth", bottom, part.thickness, true, opening);
        }
        for (outline, layer) in &part.racks {
            let curves = edge(outline);
            extrude("Rack", self.bottom(*layer), part.thickness, false, curves);
        }
        for (outline, [lowest, highest]) in &part.webs {
            let start = self.bottom(*lowest);
            let height = self.bottom(*highest) + part.thickness - start;
            extrude("Web", start, height, false, edge(outline));
        }
        for (outline, layer) in &part.wheels {
            let curves = edge(outline);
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
            racks: Vec::new(),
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
