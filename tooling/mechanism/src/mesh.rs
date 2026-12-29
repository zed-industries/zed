//! The shapes of gears and cams, and how they tie the turns of links together.
//!
//! Angles are in radians and counterclockwise, except where a design stores
//! them.

use std::f64::consts::{PI, TAU};

use crate::{
    design::{Cam, Design, Gears, Position, Rack, distance},
    motion::CurvePoint,
    solver::base_of,
};

/// Middles that are closer, as while a person drags them, have no wheels.
const LEAST_DISTANCE: f64 = 1e-6;
const PRESSURE_ANGLE: f64 = 20.;
/// Shares of the module by which teeth reach over and under the pitch circle.
const ADDENDUM: f64 = 1.;
const DEDENDUM: f64 = 1.25;
/// The material around the teeth of a ring gear, in modules.
const RIM: f64 = 3.;
const FLANK_PIECES: usize = 4;
/// Wheels with more teeth than this are drawn as circles.
const MOST_DRAWN_TEETH: u32 = 200;
/// How far a wheel may pass the end of its rack, in millimetres.
const OFF_BAR: f64 = 1e-3;
const CAM_PIECES: usize = 180;
/// Two teeth that are this close, as a share of their distance, are the same.
const SAME_PHASE: f64 = 1e-6;

pub fn direction([x, y]: Position, [to_x, to_y]: Position) -> f64 {
    (to_y - y).atan2(to_x - x)
}

/// The same angle between minus and plus half a turn.
pub fn wrapped(angle: f64) -> f64 {
    angle - TAU * (angle / TAU).round()
}

fn at_angle([x, y]: Position, angle: f64, radius: f64) -> Position {
    let (sine, cosine) = angle.sin_cos();
    [x + cosine * radius, y + sine * radius]
}

/// Two wheels that roll on each other.
#[derive(Clone, Debug)]
pub struct Mesh {
    /// The joints in the middle of the wheels.
    pub centers: [usize; 2],
    /// The links that turn with the wheels. The ground is missing.
    pub links: [Option<usize>; 2],
    /// Where the wheels touch: from each middle, along the line from the first
    /// middle to the second one.
    pub reaches: [f64; 2],
    /// The distance between two teeth along the pitch circles.
    pub pitch: f64,
}

impl Mesh {
    pub fn of(design: &Design, gears: &Gears) -> Option<Self> {
        let [one, other] = gears.joints.map(|id| design.joint_index(id));
        let centers = [one?, other?];
        let length = distance(design.joints[centers[0]].at, design.joints[centers[1]].at);
        if length < LEAST_DISTANCE {
            return None;
        }
        let [first, second] = gears.teeth.map(f64::from);
        let reaches = if gears.is_internal {
            [first, second].map(|teeth| length * teeth / (first - second))
        } else {
            [
                length * first / (first + second),
                -length * second / (first + second),
            ]
        };
        let link = |id: Option<u32>| design.links.iter().position(|link| Some(link.id) == id);
        Some(Self {
            centers,
            links: gears.links.map(link),
            reaches,
            pitch: TAU * reaches[0].abs() / first,
        })
    }

    /// How far the teeth are apart, when the wheels and the line between them
    /// have turned by these angles.
    pub fn apart(&self, wheels: [f64; 2], line: f64) -> f64 {
        self.reaches[0] * (wheels[0] - line) - self.reaches[1] * (wheels[1] - line)
    }

    /// The same distance to the nearest tooth: each gap fits each tooth.
    pub fn to_nearest(&self, apart: f64) -> f64 {
        apart - self.pitch * (apart / self.pitch).round()
    }
}

/// A wheel with teeth on a bar with teeth. The bar goes from one end to the
/// other, and the wheel rolls on the line between them.
#[derive(Clone, Debug)]
pub struct Bar {
    pub center: usize,
    /// The link that turns with the wheel, and the one with the bar.
    pub links: [usize; 2],
    pub ends: [usize; 2],
    pub pitch: f64,
    /// How far the middle of the wheel is on the left of the bar, and how far
    /// along it.
    height: f64,
    along: f64,
}

/// Where the middle of a wheel is, seen from its bar.
pub struct OnBar {
    /// The direction of the bar.
    pub way: [f64; 2],
    pub height: f64,
    pub along: f64,
    length: f64,
}

impl Bar {
    pub fn of(design: &Design, rack: &Rack) -> Option<Self> {
        let start = design.positions();
        let link = |id: u32| design.links.iter().position(|link| link.id == id);
        let mut bar = Self {
            center: design.joint_index(rack.joint)?,
            links: [link(rack.link)?, link(rack.bar)?],
            ends: design.ends_of_bar(rack.bar)?,
            pitch: 0.,
            height: 0.,
            along: 0.,
        };
        let OnBar { height, along, .. } = bar.seen(&start);
        if height.abs() < LEAST_DISTANCE {
            return None;
        }
        bar.pitch = TAU * height.abs() / f64::from(rack.teeth);
        (bar.height, bar.along) = (height, along);
        Some(bar)
    }

    pub fn seen(&self, joints: &[Position]) -> OnBar {
        let [one, other] = self.ends;
        Self::seen_from([self.center, one, other].map(|joint| joints[joint]))
    }

    /// The same from the middle of the wheel and the ends of the bar.
    pub fn seen_from([center, one, other]: [Position; 3]) -> OnBar {
        let length = distance(one, other).max(f64::MIN_POSITIVE);
        let [x, y] = [0, 1].map(|axis| (other[axis] - one[axis]) / length);
        let from = [0, 1].map(|axis| center[axis] - one[axis]);
        OnBar {
            way: [x, y],
            height: from[1] * x - from[0] * y,
            along: from[0] * x + from[1] * y,
            length,
        }
    }

    /// How far the teeth are apart, when the wheel has turned by this angle more
    /// than the bar and is this far along it.
    pub fn apart(&self, turn: f64, along: f64) -> f64 {
        self.height * turn + along - self.along
    }

    pub fn to_nearest(&self, apart: f64) -> f64 {
        apart - self.pitch * (apart / self.pitch).round()
    }

    /// How a turn of the wheel moves the bar.
    pub fn travel(&self, joints: &[Position]) -> Position {
        let OnBar { way, height, .. } = self.seen(joints);
        way.map(|side| side * height * TAU)
    }

    /// Whether the wheel is still where the bar has teeth.
    pub fn is_on(&self, joints: &[Position]) -> bool {
        let OnBar { along, length, .. } = self.seen(joints);
        along >= -OFF_BAR && along <= length + OFF_BAR
    }
}

/// The first rack that its wheel has left at an end.
pub fn off_rack(design: &Design, joints: &[Position]) -> Option<usize> {
    let is_off = |rack: &Rack| Bar::of(design, rack).is_some_and(|bar| !bar.is_on(joints));
    design.racks.iter().position(is_off)
}

/// A smooth lift through the points of a person. It never leaves the room
/// between two of them, and its acceleration never jumps.
#[derive(Clone, Debug)]
struct Profile {
    points: Vec<CurvePoint>,
    slopes: Vec<f64>,
    bends: Vec<f64>,
}

impl Profile {
    fn new(points: &[CurvePoint]) -> Self {
        let pieces: Vec<_> = points
            .windows(2)
            .map(|pair| (pair[1][0] - pair[0][0], pair[1][1] - pair[0][1]))
            .collect();
        // The last piece leads to the first one again.
        let around = |index: usize| {
            let before = (index + pieces.len() - 1) % pieces.len();
            [pieces[before], pieces[index % pieces.len()]]
        };
        let slope = |index: usize| {
            let [before, after] = around(index).map(|(width, rise)| rise / width);
            if before * after > 0. {
                2. * before * after / (before + after)
            } else {
                0.
            }
        };
        let bend = |index: usize| {
            let [(before, risen), (after, rises)] = around(index);
            // A top or a bottom is round, unless one side of it is level.
            if risen * rises < 0. {
                let steep = (risen.abs() / (before * before)).min(rises.abs() / (after * after));
                6. * steep * rises.signum()
            } else {
                0.
            }
        };
        Self {
            slopes: (0..points.len()).map(slope).collect(),
            bends: (0..points.len()).map(bend).collect(),
            points: points.to_vec(),
        }
    }

    /// The height at a share of the turn, and its first two slopes.
    fn at(&self, share: f64) -> [f64; 3] {
        let after = self.points.partition_point(|[at, _]| *at <= share);
        let index = after.clamp(1, self.points.len() - 1) - 1;
        let [[from, low], [to, high]] = [self.points[index], self.points[index + 1]];
        let width = to - from;
        let t = ((share - from) / width).clamp(0., 1.);
        let [start, end] = [index, index + 1].map(|index| self.slopes[index] * width);
        let [first, last] = [index, index + 1].map(|index| self.bends[index] * width * width);
        // The polynomial with these heights, slopes, and bends at its ends.
        let rest = high - low - start - first / 2.;
        let slope = end - start - first;
        let bend = last - first;
        let cube = 10. * rest - 4. * slope + bend / 2.;
        let fourth = -15. * rest + 7. * slope - bend;
        let fifth = 6. * rest - 3. * slope + bend / 2.;
        let height = low + t * (start + t * (first / 2. + t * (cube + t * (fourth + t * fifth))));
        let slope = start + t * (first + t * (3. * cube + t * (4. * fourth + t * 5. * fifth)));
        let bend = first + t * (6. * cube + t * (12. * fourth + t * 20. * fifth));
        [height, slope / width, bend / (width * width)]
    }
}

/// How the distance of a roller from the middle of its cam changes.
#[derive(Clone, Debug)]
pub struct Track {
    pub center: usize,
    pub follower: usize,
    pub link: usize,
    /// The distance and the direction of the roller at the start.
    base: f64,
    start: f64,
    lift: f64,
    /// The ends of the rise, of the rest at the top, and of the fall.
    ends: [f64; 3],
    /// What a person drew instead.
    profile: Option<Profile>,
}

impl Track {
    pub fn of(design: &Design, cam: &Cam) -> Option<Self> {
        let center = design.joint_index(cam.joint)?;
        let follower = design.joint_index(cam.follower)?;
        let [from, to] = [center, follower].map(|joint| design.joints[joint].at);
        let [rise, rest, fall] = cam.angles.map(f64::to_radians);
        if distance(from, to) < LEAST_DISTANCE {
            return None;
        }
        Some(Self {
            center,
            follower,
            link: design.links.iter().position(|link| link.id == cam.link)?,
            base: distance(from, to),
            start: direction(from, to),
            lift: cam.lift,
            ends: [rise, rise + rest, rise + rest + fall],
            profile: (cam.profile.len() > 1).then(|| Profile::new(&cam.profile)),
        })
    }

    /// The part of the profile under the roller, from its direction and the
    /// turn of the cam.
    pub fn place(&self, toward: f64, turn: f64) -> f64 {
        (turn - (toward - self.start)).rem_euclid(TAU)
    }

    /// The distance at a part of the profile, and its first two slopes.
    pub fn distance(&self, place: f64) -> [f64; 3] {
        if let Some(profile) = &self.profile {
            let [height, slope, bend] = profile.at(place / TAU);
            return [
                self.base + self.lift * height,
                self.lift * slope / TAU,
                self.lift * bend / (TAU * TAU),
            ];
        }
        // A cycloid starts and ends without a jump of the acceleration.
        let rise = |share: f64, over: f64| {
            let (sine, cosine) = (TAU * share).sin_cos();
            [
                self.lift * (share - sine / TAU),
                self.lift * (1. - cosine) / over,
                self.lift * TAU * sine / (over * over),
            ]
        };
        let [risen, rested, fallen] = self.ends;
        let [lift, slope, bend] = if place < risen {
            rise(place / risen, risen)
        } else if place < rested {
            [self.lift, 0., 0.]
        } else if place < fallen {
            let over = fallen - rested;
            rise((place - rested) / over, over).map(|side| -side)
        } else {
            [0.; 3]
        };
        let falls = place >= rested && place < fallen;
        let lift = if falls { self.lift + lift } else { lift };
        [self.base + lift, slope, bend]
    }

    /// The direction in which a cam pushes its roller, and how much the
    /// distance between them grows along it.
    pub fn normal(&self, toward: f64, place: f64) -> ([f64; 2], f64) {
        let [distance, slope, _] = self.distance(place);
        let (sine, cosine) = toward.sin_cos();
        let share = slope / distance;
        let steep = 1_f64.hypot(share);
        let normal = [cosine - sine * share, sine + cosine * share];
        (normal.map(|side| side / steep), steep)
    }

    /// The share of the lift at a part of the profile.
    pub fn height(&self, place: f64) -> f64 {
        let [distance, ..] = self.distance(place);
        (distance - self.base) / self.lift
    }

    fn places() -> impl Iterator<Item = f64> {
        (0..CAM_PIECES).map(|piece| TAU * piece as f64 / CAM_PIECES as f64)
    }

    /// The largest angle between the push of the cam and the way outward.
    pub fn steepest(&self) -> f64 {
        let angles = Self::places().map(|place| {
            let [distance, slope, _] = self.distance(place);
            (slope / distance).abs().atan().to_degrees()
        });
        angles.fold(0., f64::max)
    }

    /// The smallest radius with which the middle of the roller goes round a
    /// bulge of the cam. A larger roller would cut the cam away.
    pub fn sharpest(&self) -> f64 {
        let radii = Self::places().filter_map(|place| {
            let [distance, slope, bend] = self.distance(place);
            let square = distance * distance + slope * slope;
            let turning = square + slope * slope - distance * bend;
            (turning > 0.).then(|| square.powf(1.5) / turning)
        });
        radii.fold(f64::INFINITY, f64::min)
    }

    /// The edge of the cam that touches a roller of this radius.
    pub fn outline(&self, center: Position, turn: f64, roller: f64) -> Vec<Position> {
        Self::places()
            .map(|place| {
                let toward = self.start + turn - place;
                let [distance, ..] = self.distance(place);
                let (normal, _) = self.normal(toward, place);
                let at = at_angle(center, toward, distance);
                [0, 1].map(|axis| at[axis] - normal[axis] * roller)
            })
            .collect()
    }
}

/// A round body around a joint of a link, which gives it weight.
pub struct Disc {
    pub center: Position,
    pub inner: f64,
    pub outer: f64,
}

impl Disc {
    pub fn area(&self) -> f64 {
        PI * (self.outer * self.outer - self.inner * self.inner)
    }
}

/// The wheels and cams that turn with a link.
pub fn discs(design: &Design, link: u32) -> Vec<Disc> {
    let Some(index) = design.links.iter().position(|other| other.id == link) else {
        return Vec::new();
    };
    let wheels = wheels(design).into_iter();
    let wheels = wheels
        .filter(|wheel| wheel.link == Some(index))
        .map(|wheel| Disc {
            center: design.joints[wheel.joint].at,
            inner: if wheel.is_ring { wheel.radius } else { 0. },
            outer: if wheel.is_ring {
                wheel.rim()
            } else {
                wheel.radius
            },
        });
    let cams = design.cams.iter().filter(|cam| cam.link == link);
    let cams = cams.filter_map(|cam| {
        let track = Track::of(design, cam)?;
        Some(Disc {
            center: design.joints[track.center].at,
            inner: 0.,
            outer: track.base - cam.roller + cam.lift / 2.,
        })
    });
    wheels.chain(cams).collect()
}

/// A wheel with teeth. Gears that turn with the same link around the same joint
/// share one if they have the same size.
#[derive(Clone, Debug)]
pub struct Wheel {
    pub joint: usize,
    pub link: Option<usize>,
    pub radius: f64,
    pub teeth: u32,
    /// Whether the teeth look inward.
    pub is_ring: bool,
    /// The direction of the middle of one tooth at the start.
    phase: f64,
    /// The gears that it belongs to.
    pub gears: Vec<u32>,
}

impl Wheel {
    pub fn module(&self) -> f64 {
        2. * self.radius / f64::from(self.teeth)
    }

    pub fn rim(&self) -> f64 {
        self.radius + self.module() * RIM
    }

    /// The edge with the teeth, around a middle and after a turn. Each side of a
    /// tooth is thinner by the play, in modules.
    pub fn outline(&self, center: Position, turn: f64, play: f64) -> Vec<Position> {
        let module = self.module();
        if self.teeth > MOST_DRAWN_TEETH {
            return circle(center, self.radius);
        }
        // The space between two teeth of a ring has the shape of a tooth.
        let half_step = PI / f64::from(self.teeth);
        let phase = self.phase + turn + if self.is_ring { half_step } else { 0. };
        let (over, under) = if self.is_ring {
            (DEDENDUM, ADDENDUM)
        } else {
            (ADDENDUM, DEDENDUM)
        };
        let pressure = PRESSURE_ANGLE.to_radians();
        let base = self.radius * pressure.cos();
        let root = self.radius - module * under;
        let tip = self.radius + module * over;
        let involute = |radius: f64| {
            let angle = (base / radius).min(1.).acos();
            angle.tan() - angle
        };
        // Half of the angle that a tooth takes at a radius.
        let half = |radius: f64| {
            let radius = radius.max(base);
            // A space is wider where the teeth beside it are thinner.
            let play = if self.is_ring { -play } else { play };
            let thinner = play * module / self.radius;
            (half_step / 2. - thinner + involute(self.radius) - involute(radius)).max(0.)
        };
        let radii: Vec<_> = (0..=FLANK_PIECES)
            .map(|piece| root + (tip - root) * piece as f64 / FLANK_PIECES as f64)
            .collect();
        let mut outline = Vec::new();
        for tooth in 0..self.teeth {
            let middle = phase + 2. * half_step * f64::from(tooth);
            let up = radii
                .iter()
                .map(|radius| at_angle(center, middle - half(*radius), *radius));
            outline.extend(up);
            let down = radii.iter().rev();
            outline.extend(down.map(|radius| at_angle(center, middle + half(*radius), *radius)));
        }
        outline
    }
}

pub fn circle(center: Position, radius: f64) -> Vec<Position> {
    const PIECES: usize = 72;
    (0..PIECES)
        .map(|piece| at_angle(center, TAU * piece as f64 / PIECES as f64, radius))
        .collect()
}

/// The teeth of a rack at the start.
#[derive(Clone, Debug)]
pub struct Teeth {
    pub bar: Bar,
    pub rack: u32,
    module: f64,
    /// How far along the bar the middle of one tooth is.
    phase: f64,
}

impl Teeth {
    /// The edge of the bar with its teeth, where its ends are now. Each side of
    /// a tooth is thinner by the play, in modules.
    pub fn outline(&self, joints: &[Position], play: f64) -> Vec<Position> {
        let OnBar {
            way: [x, y],
            length,
            ..
        } = self.bar.seen(joints);
        let [corner, _] = self.bar.ends.map(|joint| joints[joint]);
        let side = self.bar.height.signum();
        let at = |along: f64, up: f64| {
            let up = up * side;
            [
                corner[0] + along * x - up * y,
                corner[1] + along * y + up * x,
            ]
        };
        let module = self.module;
        let (tip, root) = (module * ADDENDUM, -module * DEDENDUM);
        let half =
            |up: f64| self.bar.pitch / 4. - up * PRESSURE_ANGLE.to_radians().tan() - play * module;
        let mut outline = vec![at(0., -module * RIM), at(0., root)];
        let first = ((half(root) - self.phase) / self.bar.pitch).ceil();
        let last = ((length - half(root) - self.phase) / self.bar.pitch).floor();
        let count = (last - first + 1.).max(0.) as u32;
        if count <= MOST_DRAWN_TEETH {
            for tooth in 0..count {
                let middle = self.phase + self.bar.pitch * (first + f64::from(tooth));
                for (side, up) in [(-1., root), (-1., tip), (1., tip), (1., root)] {
                    outline.push(at(middle + side * half(up), up));
                }
            }
        }
        outline.extend([at(length, root), at(length, -module * RIM)]);
        outline
    }
}

pub fn wheels(design: &Design) -> Vec<Wheel> {
    all_teeth(design).0
}

/// All wheels, and the racks that some of them are on.
pub fn all_teeth(design: &Design) -> (Vec<Wheel>, Vec<Teeth>) {
    let mut wheels: Vec<Wheel> = Vec::new();
    for gears in &design.gears {
        let Some(mesh) = Mesh::of(design, gears) else {
            continue;
        };
        let [one, other] = mesh.centers.map(|joint| design.joints[joint].at);
        let line = direction(one, other);
        // The direction from a middle to where the wheels touch.
        let toward = |side: usize| line + if mesh.reaches[side] < 0. { PI } else { 0. };
        let radii = mesh.reaches.map(f64::abs);
        let found = [0, 1].map(|side| {
            let is_ring = gears.is_internal && gears.teeth[side] > gears.teeth[1 - side];
            wheels.iter().position(|wheel| {
                wheel.joint == mesh.centers[side]
                    && wheel.link == mesh.links[side]
                    && wheel.teeth == gears.teeth[side]
                    && wheel.is_ring == is_ring
                    && (wheel.radius - radii[side]).abs() < radii[side] * SAME_PHASE
            })
        });
        // How far a tooth is beside the place where the wheels touch.
        let beside = |side: usize, phase: f64| {
            let step = TAU / f64::from(gears.teeth[side]);
            let angle = phase - toward(side);
            (angle - step * (angle / step).round()) * mesh.reaches[side]
        };
        let known = [0, 1].map(|side| found[side].map(|index| beside(side, wheels[index].phase)));
        for side in [0, 1] {
            if let Some(index) = found[side] {
                wheels[index].gears.push(gears.id);
                continue;
            }
            let step = TAU / f64::from(gears.teeth[side]);
            // A tooth of one wheel is in the middle of a space of the other.
            let phase = match (known[1 - side], side) {
                (Some(apart), _) => apart / mesh.reaches[side] + step / 2.,
                (None, 0) => 0.,
                (None, _) => step / 2.,
            };
            wheels.push(Wheel {
                joint: mesh.centers[side],
                link: mesh.links[side],
                radius: radii[side],
                teeth: gears.teeth[side],
                is_ring: gears.is_internal && gears.teeth[side] > gears.teeth[1 - side],
                phase: toward(side) + phase,
                gears: vec![gears.id],
            });
        }
    }
    let mut racks = Vec::new();
    for rack in &design.racks {
        let Some(bar) = Bar::of(design, rack) else {
            continue;
        };
        let radius = bar.height.abs();
        let OnBar { way: [x, y], .. } = bar.seen(&design.positions());
        // The direction from the middle of the wheel to the bar.
        let toward = y.atan2(x) - PI / 2. * bar.height.signum();
        let found = wheels.iter().position(|wheel| {
            wheel.joint == bar.center
                && wheel.link == Some(bar.links[0])
                && wheel.teeth == rack.teeth
                && !wheel.is_ring
                && (wheel.radius - radius).abs() < radius * SAME_PHASE
        });
        let phase = match found {
            Some(index) => {
                wheels[index].gears.push(rack.id);
                wheels[index].phase
            }
            None => {
                wheels.push(Wheel {
                    joint: bar.center,
                    link: Some(bar.links[0]),
                    radius,
                    teeth: rack.teeth,
                    is_ring: false,
                    phase: toward,
                    gears: vec![rack.id],
                });
                toward
            }
        };
        // A tooth of the wheel is in the middle of a space of the bar.
        racks.push(Teeth {
            rack: rack.id,
            module: 2. * radius / f64::from(rack.teeth),
            phase: bar.along + bar.height * wrapped(phase - toward) + bar.pitch / 2.,
            bar,
        });
    }
    (wheels, racks)
}

/// How each link has turned from its first position.
pub fn turn_of(base: [usize; 2], from: &[Position], to: &[Position]) -> f64 {
    let toward = |joints: &[Position]| direction(joints[base[0]], joints[base[1]]);
    wrapped(toward(to) - toward(from))
}

/// The two joints that show how a link turns.
pub fn base_of_link(design: &Design, link: usize, start: &[Position]) -> Option<[usize; 2]> {
    base_of(&design.indices(&design.links[link].joints), start)
}
