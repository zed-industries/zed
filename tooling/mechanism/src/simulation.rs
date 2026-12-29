//! Lets a mechanism move under its motors, springs, and weight.

use std::f64::consts::TAU;

use rapier2d_f64::prelude::*;

use crate::{
    design::{Design, Ground, Position, Quantity, distance},
    hinge::Hinge,
    mesh::{self, Bar, Mesh, Track},
    motion::Sweep,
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
/// The time over which the first speeds are measured.
const INSTANT: f64 = 1e-6;
/// The damping that makes a joint stick until its friction gives way.
const RIGID: f64 = 1e12;
const FRICTION_ROUNDS: usize = 20;
/// The share of a gap between teeth that one step closes.
const STIFFNESS: f64 = 0.5;
/// Teeth with a pressure angle of 20° also push their wheels apart.
const SEPARATION: f64 = 0.364;

pub struct Simulation {
    world: PhysicsWorld,
    joints: Vec<Holder>,
    links: Vec<Body>,
    springs: Vec<SpringForce>,
    contacts: Vec<Contact>,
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
    /// Around the middle of its mass.
    inertia: f64,
    /// The angle between its first position and the axes.
    turned: f64,
}

struct SpringForce {
    joints: [usize; 2],
    stiffness: f64,
    rest_length: f64,
    damping: f64,
}

/// Two links that push each other with teeth, or with a cam and its roller. They
/// are held by a force and not by a rule of the engine, which has none for them.
struct Contact {
    kind: ContactKind,
    /// The links that it pushes. The ground is missing.
    links: [Option<usize>; 2],
    /// How many contacts at most share one of its links.
    shared: f64,
    /// What it did in the last step: the force on the first link, and where.
    force: Vector,
    at: Vector,
    /// How far a roller has been above its cam at most.
    largest_gap: f64,
}

enum ContactKind {
    Teeth {
        mesh: Mesh,
        /// The direction between the middles at the start.
        line: f64,
        is_internal: bool,
    },
    Cam(Track),
    /// A wheel first, and then its bar.
    Rack(Bar),
}

/// One connection of a joint, between the ground or a link and another link.
struct Pin {
    joint: usize,
    handle: ImpulseJointHandle,
    is_slot: bool,
    turning: Friction,
    sliding: Friction,
}

/// What holds a moving part back, in the units of the engine.
#[derive(Clone, Copy, Default)]
struct Friction {
    steady: f64,
    /// For each part of the force that goes through the joint.
    for_load: f64,
    /// For each part of the speed.
    for_speed: f64,
}

impl Friction {
    /// Around the pin of a joint.
    fn turning(joint: &crate::design::Joint) -> Self {
        Self {
            steady: joint.friction * 1000.,
            for_load: joint.coefficient * joint.pin_diameter() / 2.,
            for_speed: joint.drag * 1000.,
        }
    }

    /// Along the slider of a joint.
    fn sliding(joint: &crate::design::Joint) -> Self {
        Self {
            steady: joint.slider_friction * 1000.,
            for_load: joint.coefficient,
            for_speed: joint.slider_drag,
        }
    }

    fn at(&self, load: f64, speed: f64) -> f64 {
        self.steady + self.for_load * load + self.for_speed * speed.abs()
    }
}

struct MotorDrive {
    joint: usize,
    link: usize,
    friction: Friction,
    /// How fast it turned in the last step.
    turning: f64,
    speed: f64,
    angle: f64,
    sweep: Option<Sweep>,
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
pub fn sweep_of(design: &Design, joint: usize, turned: f64, speed: f64) -> Option<Sweep> {
    let limits = Hinge::of(design, joint)?
        .turns(design)?
        .map(f64::to_radians);
    let middle = (limits[0] + limits[1]) / 2.;
    // The turn that has the limits in it.
    let turned = turned - TAU * ((turned - middle) / TAU).round();
    let motion = design.joints[joint].motion.clone().unwrap_or_default();
    Sweep::new(limits, turned, speed, &motion)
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
    let length: f64 = sides.iter().map(length_of).sum();
    // Each piece with its middle, its weight, and the square of its radius of
    // gyration.
    let bars = sides.iter().map(|side| {
        let middle = (vector(side[0]) + vector(side[1])) / 2.;
        let own = length_of(side);
        (
            middle,
            design.bar_mass(link) * own / length,
            own * own / 12.,
        )
    });
    let discs = mesh::discs(design, link.id);
    let discs = discs.iter().map(|disc| {
        let spread = (disc.inner * disc.inner + disc.outer * disc.outer) / 2.;
        (vector(disc.center), Design::disc_mass(link, disc), spread)
    });
    let pieces: Vec<_> = bars.chain(discs).collect();
    let total: f64 = pieces.iter().map(|(_, weight, _)| weight).sum();
    let middle = pieces
        .iter()
        .fold(Vector::ZERO, |sum, (middle, weight, _)| {
            sum + *middle * (weight / total)
        });
    let inertia = pieces.iter().map(|(at, weight, spread)| {
        mass * weight / total * (spread + (*at - middle).length_squared())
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
        // Friction and the pins of a joint change each other, so that a joint at
        // rest would creep if they were only solved once.
        let has_friction = |joint: &crate::design::Joint| {
            joint.turns_with_friction() || joint.slides_with_friction()
        };
        if design.joints.iter().any(has_friction) {
            world.integration_parameters.num_internal_pgs_iterations = FRICTION_ROUNDS;
        }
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
                        friction: Friction::turning(&design.joints[joint]),
                        turning: 0.,
                        speed,
                        angle: sweep.as_ref().map_or(turned, |sweep| sweep.state().0),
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
                inertia,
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
                let pin = if joint.turns_with_friction() {
                    pin.motor_model(MotorModel::ForceBased)
                        .motor_velocity(0., RIGID)
                        .motor_max_force(joint.friction * 1000.)
                } else {
                    pin
                };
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
                    turning: Friction::turning(joint),
                    sliding: Friction::sliding(joint),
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
                    let mut slot: GenericJoint = slot.into();
                    for (axis, has_friction, friction) in [
                        (
                            JointAxis::LinX,
                            joint.slides_with_friction(),
                            joint.slider_friction,
                        ),
                        (JointAxis::AngX, joint.turns_with_friction(), joint.friction),
                    ] {
                        if has_friction {
                            slot.set_motor_model(axis, MotorModel::ForceBased)
                                .set_motor_velocity(axis, 0., RIGID)
                                .set_motor_max_force(axis, friction * 1000.);
                        }
                    }
                    join(ground, links[first].handle, slot, true);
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
        let teeth = design.gears.iter().filter_map(|gears| {
            let mesh = Mesh::of(design, gears)?;
            let [one, other] = mesh.centers.map(|joint| start[joint]);
            let links = mesh.links;
            let kind = ContactKind::Teeth {
                line: mesh::direction(one, other),
                is_internal: gears.is_internal,
                mesh,
            };
            Some((kind, links))
        });
        let cams = design.cams.iter().filter_map(|cam| {
            let track = Track::of(design, cam)?;
            let Holder::Link(roller, _) = holders[track.follower] else {
                return None;
            };
            let links = [Some(roller), Some(track.link)];
            Some((ContactKind::Cam(track), links))
        });
        let racks = design.racks.iter().filter_map(|rack| {
            let bar = Bar::of(design, rack)?;
            let links = bar.links.map(Some);
            Some((ContactKind::Rack(bar), links))
        });
        let contacts: Vec<_> = teeth.chain(cams).chain(racks).collect();
        let shares = |link: &Option<usize>| {
            let is_on = |(_, links): &&(ContactKind, [Option<usize>; 2])| links.contains(link);
            link.map_or(1, |_| contacts.iter().filter(is_on).count())
        };
        let shared: Vec<_> = contacts
            .iter()
            .map(|(_, links)| links.iter().map(shares).max().unwrap_or(1) as f64)
            .collect();
        let contacts = contacts.into_iter().zip(shared);
        let contacts = contacts
            .map(|((kind, links), shared)| Contact {
                kind,
                links,
                shared,
                force: Vector::ZERO,
                at: Vector::ZERO,
                largest_gap: 0.,
            })
            .collect();
        Self {
            world,
            contacts,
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

    /// Where on its curve a motor is. The second half is the way back.
    pub fn sweep_time(&self, motor: usize) -> Option<f64> {
        Some(self.drives.get(motor)?.sweep.as_ref()?.share())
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
        for index in 0..self.drives.len() {
            self.drives[index].turning = self.body(self.drives[index].link).angvel();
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
        self.rub();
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
        for index in 0..self.contacts.len() {
            self.push_apart(index);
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

    /// Fits the friction to the forces and the speeds of the last step. As much
    /// as holds a joint at rest also slows it down while it moves.
    fn rub(&mut self) {
        for index in 0..self.pins.len() {
            let pin = &self.pins[index];
            let changes = |friction: &Friction| friction.for_load > 0. || friction.for_speed > 0.;
            if !changes(&pin.turning) && !(pin.is_slot && changes(&pin.sliding)) {
                continue;
            }
            let Some(joint) = self.world.impulse_joints.get(pin.handle) else {
                continue;
            };
            let [one, other] = [joint.body1(), joint.body2()].map(|body| &self.world.bodies[body]);
            let load = self.pin_force(pin).length();
            let turning = pin.turning.at(load, other.angvel() - one.angvel());
            let sliding = pin.sliding.at(load, self.joint_speed(pin.joint).length());
            let (handle, is_slot) = (pin.handle, pin.is_slot);
            if let Some(joint) = self.world.impulse_joints.get_mut(handle, true) {
                joint.data.set_motor_max_force(JointAxis::AngX, turning);
                if is_slot {
                    joint.data.set_motor_max_force(JointAxis::LinX, sliding);
                }
            }
        }
    }

    /// Pushes the two sides of a contact, so that they stay together.
    fn push_apart(&mut self, index: usize) {
        let contact = &self.contacts[index];
        // The direction of the push on the first link, how far that link has
        // gone the wrong way along it, and a push that goes with it.
        let (at, normal, gap, aside) = match &contact.kind {
            ContactKind::Teeth {
                mesh,
                line,
                is_internal,
            } => {
                let [one, other] = mesh.centers.map(|joint| self.joint(joint));
                let along = (other - one).normalize_or_zero();
                let turn =
                    |link: Option<usize>| link.map_or(0., |link| self.angle_of(&self.links[link]));
                let line = mesh::wrapped(along.y.atan2(along.x) - line);
                let gap = mesh.to_nearest(mesh.apart(mesh.links.map(turn), line));
                let outward = if *is_internal { along } else { -along };
                let at = one + along * mesh.reaches[0];
                (
                    at,
                    Vector::new(-along.y, along.x),
                    gap,
                    outward * SEPARATION,
                )
            }
            ContactKind::Cam(track) => {
                let [center, roller] =
                    [track.center, track.follower].map(|joint| self.joint(joint));
                let from = roller - center;
                let toward = from.y.atan2(from.x);
                let turn = self.angle_of(&self.links[track.link]);
                let place = track.place(toward, turn);
                let (normal, steep) = track.normal(toward, place);
                let [wanted, ..] = track.distance(place);
                let gap = (from.length() - wanted) / steep;
                (roller, vector(normal), gap, Vector::ZERO)
            }
            ContactKind::Rack(bar) => {
                let mut joints = [[0.; 2]; 3];
                for (place, joint) in [bar.center, bar.ends[0], bar.ends[1]].iter().enumerate() {
                    let at = self.joint(*joint);
                    joints[place] = [at.x, at.y];
                }
                let turn = bar.links.map(|link| self.angle_of(&self.links[link]));
                let on_bar = Bar::seen_from(joints);
                let way = vector(on_bar.way);
                let gap = bar.to_nearest(bar.apart(turn[0] - turn[1], on_bar.along));
                let away = Vector::new(-way.y, way.x) * on_bar.height;
                (
                    vector(joints[0]) - away,
                    way,
                    gap,
                    away.normalize_or_zero() * SEPARATION,
                )
            }
        };
        let speed = |link: Option<usize>| {
            link.map_or(Vector::ZERO, |link| self.body(link).velocity_at_point(at))
        };
        let speed = (speed(contact.links[0]) - speed(contact.links[1])).dot(normal);
        let lightness: f64 = contact
            .links
            .iter()
            .flatten()
            .map(|link| self.lightness(*link, at, normal))
            .sum();
        let is_open = matches!(contact.kind, ContactKind::Cam(_)) && gap > 0.;
        let mut force = 0.;
        if lightness > 0. && !is_open {
            // Any further mass on the links makes this only softer, so that it
            // never shakes.
            let mass = 1. / (lightness * contact.shared);
            force = -(STIFFNESS * gap * RATE + speed) * mass * RATE;
            if matches!(contact.kind, ContactKind::Cam(_)) {
                force = force.max(0.);
            }
        }
        let force = normal * force + aside * force.abs();
        for (link, force) in contact.links.into_iter().zip([force, -force]) {
            if let Some(link) = link {
                let handle = self.links[link].handle;
                self.world.bodies[handle].add_force_at_point(force, at, true);
            }
        }
        let contact = &mut self.contacts[index];
        contact.force = force;
        contact.at = at;
        contact.largest_gap = contact.largest_gap.max(if is_open { gap } else { 0. });
    }

    /// How much a push moves a free link at a point.
    fn lightness(&self, link: usize, at: Vector, normal: Vector) -> f64 {
        if self.drives.iter().any(|drive| drive.link == link) {
            return 0.;
        }
        let Body { mass, inertia, .. } = self.links[link];
        let lever = cross(at - self.body(link).center_of_mass(), normal);
        1. / mass + lever * lever / inertia
    }

    /// The first cam whose roller has left it by more than this.
    pub fn lifted_off(&self, least: f64) -> Option<(usize, f64)> {
        let cams = self.contacts.iter();
        let cams = cams.filter(|contact| matches!(contact.kind, ContactKind::Cam(_)));
        let mut gaps = cams.map(|contact| contact.largest_gap).enumerate();
        gaps.find(|(_, gap)| *gap > least)
    }

    /// The torque with which a pin holds its second body back.
    fn friction(&self, joint: &ImpulseJoint) -> f64 {
        let motor = &joint.data.motors[JointAxis::AngX as usize];
        if motor.damping > 0. {
            motor.impulse * -RATE
        } else {
            0.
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
        // What the pins take.
        let mut held = 0.;
        let mut loads = Vector::ZERO;
        let mut add = |force: Vector, at: Vector| {
            torque -= cross(at - center, force);
            loads += force;
        };
        for pin in &self.pins {
            let Some(joint) = self.world.impulse_joints.get(pin.handle) else {
                continue;
            };
            let force = self.pin_force(pin);
            let friction = self.friction(joint);
            if joint.body1() == handle {
                add(-force, self.joint(pin.joint));
                held += friction;
            } else if joint.body2() == handle {
                add(force, self.joint(pin.joint));
                held -= friction;
            }
        }
        for contact in &self.contacts {
            for (link, force) in contact
                .links
                .into_iter()
                .zip([contact.force, -contact.force])
            {
                if link == Some(drive.link) {
                    add(force, contact.at);
                }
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
        let turning = body.angvel();
        if turning != 0. {
            // What the motor loses in its own joint, which also carries what
            // moves the mass of the link around.
            let out = body.center_of_mass() - center;
            let speeding = (turning - drive.turning) * RATE;
            let change = Vector::new(-out.y, out.x) * speeding - out * (turning * turning);
            let load = (change * self.links[drive.link].mass - loads).length();
            held += drive.friction.at(load, turning) * turning.signum();
        }
        torque + held
    }

    /// The force that goes through a joint. At a motor it is what the motor
    /// holds, apart from the weight of the link that it turns.
    fn joint_force(&self, joint: usize) -> f64 {
        let pins = self.pins.iter().filter(|pin| pin.joint == joint);
        pins.fold(0., |most: f64, pin| most.max(self.pin_force(pin).length()))
    }

    fn contact_force(&self, contact: usize, quantity: Quantity) -> Option<f64> {
        let contact = self.contacts.get(contact)?;
        (quantity == Quantity::Force).then(|| contact.force.length() / 1e3)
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
            Item::Gears(index) => self.contact_force(index, quantity),
            Item::Cam(index) => {
                let is_cam = |contact: &Contact| matches!(contact.kind, ContactKind::Cam(_));
                self.contact_force(self.contacts.iter().position(is_cam)? + index, quantity)
            }
            Item::Rack(index) => {
                let is_rack = |contact: &Contact| matches!(contact.kind, ContactKind::Rack(_));
                self.contact_force(self.contacts.iter().position(is_rack)? + index, quantity)
            }
        }
    }
}

/// An item by its place in the list of its kind.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Item {
    Joint(usize),
    Link(usize),
    Spring(usize),
    Gears(usize),
    Cam(usize),
    Rack(usize),
}

impl Item {
    pub fn of(design: &Design, id: u32) -> Option<Self> {
        let link = design.links.iter().position(|link| link.id == id);
        let spring = || design.springs.iter().position(|spring| spring.id == id);
        let gears = || design.gears.iter().position(|gears| gears.id == id);
        let cam = || design.cams.iter().position(|cam| cam.id == id);
        let rack = || design.racks.iter().position(|rack| rack.id == id);
        design
            .joint_index(id)
            .map(Self::Joint)
            .or_else(|| link.map(Self::Link))
            .or_else(|| spring().map(Self::Spring))
            .or_else(|| gears().map(Self::Gears))
            .or_else(|| cam().map(Self::Cam))
            .or_else(|| rack().map(Self::Rack))
    }
}
