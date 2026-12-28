//! Lets a mechanism move under its motors, springs, and weight.

use std::f64::consts::TAU;

use rapier2d_f64::prelude::*;

use crate::{
    design::{Design, Ground, Position, Quantity, distance},
    hinge::Hinge,
    solver::{Drive, base_of, size_of},
};

/// Steps for each second. This keeps the joints of a linkage at 600 turns a
/// minute within 0.002 mm, and its torque within 1%.
pub const RATE: f64 = 16000.;
const GRAVITY: f64 = 9810.;
/// Joints that are farther apart than this share of the size have locked.
const LARGEST_GAP: f64 = 5e-4;
/// How fast a held link follows the mouse, in radians for each second.
const HAND_RATE: f64 = 60.;
/// The share of its way in which a motor slows down before a limit.
const SLOWING_SHARE: f64 = 0.05;
/// The time over which the first speeds are measured.
const INSTANT: f64 = 1e-6;

pub struct Simulation {
    world: PhysicsWorld,
    joints: Vec<Holder>,
    links: Vec<Body>,
    springs: Vec<SpringForce>,
    pins: Vec<Pin>,
    drives: Vec<MotorDrive>,
    hand: Option<Hand>,
    size: f64,
    stops: Vec<Hinge>,
    /// The speeds of the joints one step ago, for their accelerations.
    last_speeds: Vec<Vector>,
}

/// What a joint moves with.
enum Holder {
    Link(usize, Vector),
    /// Nothing carries it, so it stays.
    Nothing(Vector),
}

struct Body {
    handle: RigidBodyHandle,
    mass: f64,
    /// The angle between its first position and the axes.
    turned: f64,
}

struct SpringForce {
    joints: [usize; 2],
    stiffness: f64,
    rest_length: f64,
    damping: f64,
}

/// One connection of a joint, between the ground or a link and another link.
struct Pin {
    joint: usize,
    handle: ImpulseJointHandle,
    is_slot: bool,
}

struct MotorDrive {
    joint: usize,
    link: usize,
    speed: f64,
    angle: f64,
    sweep: Option<Sweep>,
}

/// How a motor goes there and back between two angles, in radians. It slows
/// down before each of them, because turning back at once would need an endless
/// force.
#[derive(Clone, Copy, Debug)]
pub struct Sweep {
    lowest: f64,
    span: f64,
    /// Always positive.
    speed: f64,
    /// The time since it was at the lowest angle.
    time: f64,
}

impl Sweep {
    /// Goes on from an angle between the limits, in the direction of the speed.
    pub fn new([lowest, highest]: [f64; 2], angle: f64, speed: f64) -> Option<Self> {
        if speed == 0. {
            return None;
        }
        let mut sweep = Self {
            lowest,
            span: highest - lowest,
            speed: speed.abs(),
            time: 0.,
        };
        let passed = (angle - lowest).clamp(0., sweep.span);
        let (slowing, half) = (sweep.slowing(), sweep.half());
        let ramp = |way: f64| (2. * way * slowing / sweep.speed).sqrt();
        let slow = sweep.speed * slowing / 2.;
        let time = if passed < slow {
            ramp(passed)
        } else if passed > sweep.span - slow {
            half - ramp(sweep.span - passed)
        } else {
            slowing + (passed - slow) / sweep.speed
        };
        sweep.time = if speed > 0. { time } else { 2. * half - time };
        Some(sweep)
    }

    /// The time that it takes to stop.
    fn slowing(&self) -> f64 {
        2. * SLOWING_SHARE * self.span / self.speed
    }

    /// The time from one limit to the other.
    fn half(&self) -> f64 {
        self.slowing() + self.span / self.speed
    }

    pub fn advance(&mut self, time: f64) {
        self.time = (self.time + time).rem_euclid(2. * self.half());
    }

    /// The angle and the speed.
    pub fn state(&self) -> (f64, f64) {
        let (half, slowing) = (self.half(), self.slowing());
        let (time, direction) = if self.time <= half {
            (self.time, 1.)
        } else {
            (2. * half - self.time, -1.)
        };
        let slow = self.speed * slowing / 2.;
        let (passed, speed) = if time < slowing {
            let speed = self.speed * time / slowing;
            (speed * time / 2., speed)
        } else if time > half - slowing {
            let left = half - time;
            let speed = self.speed * left / slowing;
            (self.span - speed * left / 2., speed)
        } else {
            (slow + self.speed * (time - slowing), self.speed)
        };
        (self.lowest + passed, speed * direction)
    }
}

struct Hand {
    link: usize,
    place: Vector,
    target: Vector,
}

fn vector([x, y]: Position) -> Vector {
    Vector::new(x, y)
}

fn cross(one: Vector, other: Vector) -> f64 {
    one.x * other.y - one.y * other.x
}

/// The angle by which each link is turned from its first position.
pub fn link_angles(design: &Design, joints: &[Position]) -> Vec<f64> {
    let start = design.positions();
    let angle = |link: &crate::design::Link| {
        let base = base_of(&design.indices(&link.joints), &start)?;
        let direction = |joints: &[Position]| {
            let [one, other] = base.map(|index| joints[index]);
            (other[1] - one[1]).atan2(other[0] - one[0])
        };
        Some((direction(joints) - direction(&start)).rem_euclid(TAU))
    };
    design
        .links
        .iter()
        .map(|link| angle(link).unwrap_or(0.))
        .collect()
}

/// The angles by which the motors have turned.
pub fn motor_turns(design: &Design, joints: &[Position]) -> Vec<f64> {
    let angles = link_angles(design, joints);
    let of_link = |id: u32| design.links.iter().position(|link| link.id == id);
    design
        .motors()
        .filter_map(|(_, motor)| angles.get(of_link(motor.link)?).copied())
        .collect()
}

/// The way of a motor that has limits, from a turn since the first position.
fn sweep_of(design: &Design, joint: usize, turned: f64, speed: f64) -> Option<Sweep> {
    let limits = Hinge::of(design, joint)?
        .turns(design)?
        .map(f64::to_radians);
    let middle = (limits[0] + limits[1]) / 2.;
    // The turn that has the limits in it.
    let turned = turned - TAU * ((turned - middle) / TAU).round();
    Sweep::new(limits, turned, speed)
}

/// How fast the joints go when the motors turn at their speeds.
fn first_speeds(design: &Design, joints: &[Position]) -> Vec<Vector> {
    let turns = motor_turns(design, joints);
    let mut drive = Drive::resume(design, joints, &turns);
    let next: Vec<_> = design
        .motors()
        .zip(&turns)
        .map(|((joint, motor), turn)| {
            let speed = motor.speed / 60. * TAU;
            let sweep = sweep_of(design, joint, *turn, speed);
            turn + sweep.map_or(speed, |sweep| sweep.state().1) * INSTANT
        })
        .collect();
    if next.is_empty() || !drive.turn_to(&next) {
        return vec![Vector::ZERO; joints.len()];
    }
    drive
        .joints
        .iter()
        .zip(joints)
        .map(|(after, before)| (vector(*after) - vector(*before)) / INSTANT)
        .collect()
}

/// The middle of the mass of a link, and its inertia around it.
fn mass_of(design: &Design, link: &crate::design::Link) -> (Vector, f64, f64) {
    let mass = design.mass(link) / 1000.;
    let sides = design.sides(link);
    let length_of = |[one, other]: &[Position; 2]| distance(*one, *other).max(1e-6);
    let total: f64 = sides.iter().map(length_of).sum();
    let middle_of = |[one, other]: &[Position; 2]| (vector(*one) + vector(*other)) / 2.;
    let middle = sides.iter().fold(Vector::ZERO, |sum, side| {
        sum + middle_of(side) * (length_of(side) / total)
    });
    let inertia = sides.iter().map(|side| {
        let length = length_of(side);
        let from_middle = (middle_of(side) - middle).length_squared();
        mass * length / total * (length * length / 12. + from_middle)
    });
    (middle, mass, inertia.sum())
}

impl Simulation {
    /// Starts from positions of the joints that hold all links together.
    pub fn new(design: &Design, joints: &[Position]) -> Self {
        let start = design.positions();
        let size = size_of(&start);
        let mut world = PhysicsWorld::default();
        let gravity = if design.has_gravity { -GRAVITY } else { 0. };
        world.gravity = Vector::new(0., gravity);
        world.integration_parameters.dt = 1. / RATE;
        world.integration_parameters.length_unit = size;
        // Rapier tells the forces of the last round only, so that more rounds
        // would make them wrong. Short steps make the links hold instead.
        world.integration_parameters.num_solver_iterations = 1;
        let ground = world.insert_body(RigidBodyBuilder::fixed());

        let speeds = first_speeds(design, joints);
        let angles = link_angles(design, joints);
        let mut links = Vec::new();
        let mut places = Vec::new();
        let mut drives = Vec::new();
        for (index, (link, turned)) in design.links.iter().zip(angles).enumerate() {
            let members = design.indices(&link.joints);
            let motor = design
                .motors()
                .find(|(joint, motor)| motor.link == link.id && members.contains(joint));
            // A motor turns a link around the origin of its body.
            let origin = motor.map_or(members[0], |(joint, _)| joint);
            let rotation = Rotation::new(turned);
            let (middle, mass, inertia) = mass_of(design, link);
            let middle = middle - vector(start[origin]);
            let far = members
                .iter()
                .copied()
                .max_by(|one, other| {
                    let length = |joint: usize| distance(start[origin], start[joint]);
                    length(*one).total_cmp(&length(*other))
                })
                .unwrap_or(origin);
            let along = vector(joints[far]) - vector(joints[origin]);
            let turning = cross(along, speeds[far] - speeds[origin]) / along.length_squared();
            let body = match motor {
                Some((joint, motor)) => {
                    let speed = motor.speed / 60. * TAU;
                    let sweep = sweep_of(design, joint, turned, speed);
                    drives.push(MotorDrive {
                        joint,
                        link: index,
                        speed,
                        angle: sweep.map_or(turned, |sweep| sweep.state().0),
                        sweep,
                    });
                    RigidBodyBuilder::kinematic_position_based()
                }
                None => {
                    let to_middle = rotation * middle;
                    let around = Vector::new(-to_middle.y, to_middle.x) * turning;
                    RigidBodyBuilder::dynamic()
                        .linvel(speeds[origin] + around)
                        .angvel(turning)
                }
            };
            let handle = world.insert_body(
                body.translation(vector(joints[origin]))
                    .rotation(turned)
                    .can_sleep(false)
                    .additional_mass_properties(MassProperties::new(middle, mass, inertia)),
            );
            links.push(Body {
                handle,
                mass,
                turned: 0.,
            });
            places.push(vector(start[origin]));
        }

        let stops: Vec<_> = Hinge::all(design)
            .filter(|hinge| hinge.limits.is_some() && !hinge.is_driven)
            .collect();
        let mut pins = Vec::new();
        let mut holders = Vec::new();
        for (index, joint) in design.joints.iter().enumerate() {
            let at = vector(joint.at);
            let members: Vec<_> = (0..links.len())
                .filter(|link| design.links[*link].joints.contains(&joint.id))
                .collect();
            let Some((&first, others)) = members.split_first() else {
                holders.push(Holder::Nothing(at));
                continue;
            };
            holders.push(Holder::Link(first, at - places[first]));
            let is_driven = |link: &usize| {
                let turns = |drive: &MotorDrive| drive.link == *link && drive.joint == index;
                drives.iter().any(turns)
            };
            let turns = stops
                .iter()
                .find(|hinge| hinge.joint == index)
                .and_then(|hinge| Some((hinge.link, hinge.turns(design)?)));
            // The place of the second link tells whether the limits are for it.
            let pin = |one: Vector, other: Vector, link: usize| {
                let pin = RevoluteJointBuilder::new()
                    .local_anchor1(one)
                    .local_anchor2(other)
                    .contacts_enabled(false);
                match turns {
                    Some((limited, turns)) if limited == link => {
                        pin.limits(turns.map(f64::to_radians))
                    }
                    _ => pin,
                }
            };
            let mut join = |one, other, data: GenericJoint, is_slot| {
                let handle = world.insert_impulse_joint(one, other, data);
                pins.push(Pin {
                    joint: index,
                    handle,
                    is_slot,
                });
            };
            match joint.ground {
                Ground::Fixed => {
                    for link in members.iter().filter(|link| !is_driven(link)) {
                        let pin = pin(at, at - places[*link], *link);
                        join(ground, links[*link].handle, pin.into(), false);
                    }
                    continue;
                }
                Ground::Slider { angle } => {
                    let (sine, cosine) = angle.to_radians().sin_cos();
                    let slot = PinSlotJointBuilder::new(Vector::new(cosine, sine))
                        .local_anchor1(at)
                        .local_anchor2(at - places[first])
                        .contacts_enabled(false);
                    join(ground, links[first].handle, slot.into(), true);
                }
                Ground::Free => {}
            }
            for link in others {
                let pin = pin(at - places[first], at - places[*link], *link);
                join(links[first].handle, links[*link].handle, pin.into(), false);
            }
        }
        let springs = design
            .springs
            .iter()
            .filter_map(|spring| {
                Some(SpringForce {
                    joints: design.indices(&spring.joints).try_into().ok()?,
                    // Forces are in thousandths of a newton, as masses are in
                    // kilograms and lengths in millimetres.
                    stiffness: spring.stiffness * 1000.,
                    rest_length: spring.rest_length,
                    damping: spring.damping * 1000.,
                })
            })
            .collect();
        Self {
            world,
            joints: holders,
            links,
            springs,
            pins,
            drives,
            hand: None,
            size,
            stops,
            last_speeds: speeds,
        }
    }

    fn body(&self, link: usize) -> &RigidBody {
        &self.world.bodies[self.links[link].handle]
    }

    fn joint(&self, joint: usize) -> Vector {
        match self.joints[joint] {
            Holder::Link(link, place) => *self.body(link).position() * place,
            Holder::Nothing(at) => at,
        }
    }

    fn joint_speed(&self, joint: usize) -> Vector {
        match self.joints[joint] {
            Holder::Link(link, place) => {
                let body = self.body(link);
                body.velocity_at_point(*body.position() * place)
            }
            Holder::Nothing(_) => Vector::ZERO,
        }
    }

    pub fn positions(&self) -> Vec<Position> {
        (0..self.joints.len())
            .map(|joint| {
                let at = self.joint(joint);
                [at.x, at.y]
            })
            .collect()
    }

    /// How far the motors have turned, in radians.
    pub fn motor_angles(&self) -> Vec<f64> {
        self.drives.iter().map(|drive| drive.angle).collect()
    }

    /// Holds a point of a link, which then follows `drag`.
    pub fn hold(&mut self, link: usize, at: Position) {
        let place = self.body(link).position().inverse() * vector(at);
        self.hand = Some(Hand {
            link,
            place,
            target: vector(at),
        });
    }

    pub fn drag(&mut self, to: Position) {
        if let Some(hand) = &mut self.hand {
            hand.target = vector(to);
        }
    }

    pub fn let_go(&mut self) {
        self.hand = None;
    }

    /// Goes one step on. Returns whether the links still hold together.
    pub fn step(&mut self) -> bool {
        for joint in 0..self.joints.len() {
            self.last_speeds[joint] = self.joint_speed(joint);
        }
        for drive in &mut self.drives {
            match &mut drive.sweep {
                Some(sweep) => {
                    sweep.advance(1. / RATE);
                    (drive.angle, _) = sweep.state();
                }
                None => drive.angle += drive.speed / RATE,
            }
            let handle = self.links[drive.link].handle;
            self.world.bodies[handle].set_next_kinematic_rotation(Rotation::new(drive.angle));
        }
        for body in &self.links {
            let body = &mut self.world.bodies[body.handle];
            body.reset_forces(true);
            body.reset_torques(true);
        }
        for index in 0..self.springs.len() {
            let force = self.spring_force(index);
            let [one, other] = self.springs[index].joints;
            self.push(one, force);
            self.push(other, -force);
        }
        if let Some(hand) = &self.hand {
            let body = self.body(hand.link);
            let at = *body.position() * hand.place;
            let mass: f64 = self.links.iter().map(|link| link.mass).sum();
            let pull = (hand.target - at) * (mass * HAND_RATE * HAND_RATE);
            let force = pull - body.velocity_at_point(at) * (2. * mass * HAND_RATE);
            let handle = self.links[hand.link].handle;
            self.world.bodies[handle].add_force_at_point(force, at, true);
        }
        let before: Vec<_> = self.links.iter().map(|link| self.angle_of(link)).collect();
        self.world.step();
        for (index, before) in before.into_iter().enumerate() {
            let turn = self.angle_of(&self.links[index]) - before;
            let turn = turn - TAU * (turn / TAU).round();
            self.links[index].turned += turn;
        }
        self.gap() <= LARGEST_GAP * self.size
    }

    /// The first joint that is farther than this past its limits. With a number
    /// below zero, it only has to be near them.
    pub fn joint_past_limits(&self, slack: f64) -> Option<usize> {
        if self.stops.is_empty() {
            return None;
        }
        let joints = self.positions();
        let mut stops = self.stops.iter();
        let forced = stops.find(|hinge| !hinge.is_within(&joints, slack))?;
        Some(forced.joint)
    }

    fn angle_of(&self, link: &Body) -> f64 {
        self.world.bodies[link.handle].rotation().angle()
    }

    fn push(&mut self, joint: usize, force: Vector) {
        if let Holder::Link(link, _) = self.joints[joint] {
            let at = self.joint(joint);
            let handle = self.links[link].handle;
            self.world.bodies[handle].add_force_at_point(force, at, true);
        }
    }

    /// The force of a spring on its first joint.
    fn spring_force(&self, index: usize) -> Vector {
        let spring = &self.springs[index];
        let [one, other] = spring.joints;
        let along = self.joint(other) - self.joint(one);
        let length = along.length().max(1e-9);
        let direction = along / length;
        let speed = (self.joint_speed(other) - self.joint_speed(one)).dot(direction);
        direction * (spring.stiffness * (length - spring.rest_length) + spring.damping * speed)
    }

    /// How far the two sides of a joint are apart at most.
    fn gap(&self) -> f64 {
        let gaps = self.pins.iter().filter_map(|pin| {
            let joint = self.world.impulse_joints.get(pin.handle)?;
            let one = *self.world.bodies[joint.body1()].position() * joint.data.local_anchor1();
            let other = *self.world.bodies[joint.body2()].position() * joint.data.local_anchor2();
            let apart = other - one;
            Some(if pin.is_slot {
                // Rapier's `local_axis1` would add the place of the joint. The
                // ground, which has the slot, is never turned.
                cross(joint.data.local_frame1.rotation * Vector::X, apart).abs()
            } else {
                apart.length()
            })
        });
        // Numbers that are not finite count as a gap too.
        gaps.fold(0., |most: f64, gap| if gap <= most { most } else { gap })
    }

    /// The force that a connection puts on its second body, in the directions
    /// of the axes.
    fn pin_force(&self, pin: &Pin) -> Vector {
        let Some(joint) = self.world.impulse_joints.get(pin.handle) else {
            return Vector::ZERO;
        };
        let impulse = Vector::new(joint.impulses.x, joint.impulses.y);
        let turned = self.world.bodies[joint.body1()].rotation();
        // Rapier counts what the first body gets.
        *turned * (joint.data.local_frame1.rotation * impulse) * -RATE
    }

    /// The torque that a motor needs, around its joint.
    fn torque(&self, drive: &MotorDrive) -> f64 {
        let center = self.joint(drive.joint);
        let handle = self.links[drive.link].handle;
        let mut torque = 0.;
        let mut add = |force: Vector, at: Vector| torque -= cross(at - center, force);
        for pin in &self.pins {
            let Some(joint) = self.world.impulse_joints.get(pin.handle) else {
                continue;
            };
            let force = self.pin_force(pin);
            if joint.body1() == handle {
                add(-force, self.joint(pin.joint));
            } else if joint.body2() == handle {
                add(force, self.joint(pin.joint));
            }
        }
        for (index, spring) in self.springs.iter().enumerate() {
            let force = self.spring_force(index);
            for (joint, force) in spring.joints.into_iter().zip([force, -force]) {
                if matches!(self.joints[joint], Holder::Link(link, _) if link == drive.link) {
                    add(force, self.joint(joint));
                }
            }
        }
        let body = self.body(drive.link);
        let weight = self.world.gravity * self.links[drive.link].mass;
        add(weight, body.center_of_mass());
        torque
    }

    /// The force that goes through a joint. At a motor it is what the motor
    /// holds, apart from the weight of the link that it turns.
    fn joint_force(&self, joint: usize) -> f64 {
        let pins = self.pins.iter().filter(|pin| pin.joint == joint);
        pins.fold(0., |most: f64, pin| most.max(self.pin_force(pin).length()))
    }

    /// A value in units without a prefix, or in degrees.
    pub fn measure(&self, item: Item, quantity: Quantity) -> Option<f64> {
        match item {
            Item::Joint(joint) => Some(match quantity {
                Quantity::X => self.joint(joint).x / 1e3,
                Quantity::Y => self.joint(joint).y / 1e3,
                Quantity::Speed => self.joint_speed(joint).length() / 1e3,
                Quantity::Acceleration => {
                    let change = self.joint_speed(joint) - self.last_speeds[joint];
                    change.length() * RATE / 1e3
                }
                Quantity::Force => self.joint_force(joint) / 1e3,
                Quantity::Torque => {
                    let drive = self.drives.iter().find(|drive| drive.joint == joint)?;
                    self.torque(drive) / 1e6
                }
                Quantity::Angle | Quantity::AngularSpeed | Quantity::Length => return None,
            }),
            Item::Link(link) => match quantity {
                Quantity::Angle => Some(self.links[link].turned.to_degrees()),
                Quantity::AngularSpeed => Some(self.body(link).angvel().to_degrees()),
                _ => None,
            },
            Item::Spring(spring) => match quantity {
                Quantity::Force => Some(self.spring_force(spring).length() / 1e3),
                Quantity::Length => {
                    let [one, other] = self.springs[spring].joints.map(|joint| self.joint(joint));
                    Some((other - one).length() / 1e3)
                }
                _ => None,
            },
        }
    }
}

/// An item by its place in the list of its kind.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Item {
    Joint(usize),
    Link(usize),
    Spring(usize),
}

impl Item {
    pub fn of(design: &Design, id: u32) -> Option<Self> {
        let link = design.links.iter().position(|link| link.id == id);
        let spring = || design.springs.iter().position(|spring| spring.id == id);
        design
            .joint_index(id)
            .map(Self::Joint)
            .or_else(|| link.map(Self::Link))
            .or_else(|| spring().map(Self::Spring))
    }
}
