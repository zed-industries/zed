//! What a mechanism is made of, and how its file stores it.
//!
//! Lengths are in millimetres, angles in degrees, and masses in grams. The
//! positions of the joints are those at time zero, and give the links their
//! lengths.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{
    mesh,
    motion::{CurvePoint, Motion, check_points},
    solver::base_of,
};

pub type Result<T> = std::result::Result<T, String>;
pub type Position = [f64; 2];

const VERSION: u32 = 1;
/// The mass of a link for each square millimetre of its side: aluminium, 14 mm
/// wide.
const GRAMS_PER_SQUARE_MILLIMETRE: f64 = 0.0378;
/// The mass of a wheel or a cam for each cubic millimetre: aluminium.
const GRAMS_PER_CUBIC_MILLIMETRE: f64 = 0.0027;
/// Directions whose sine differs by less than this are parallel.
const PARALLEL: f64 = 1e-6;
/// How thick a pin is unless a person says otherwise, in millimetres.
const PIN_DIAMETER: f64 = 5.;
/// The numbers of teeth that a wheel can have.
const TEETH: std::ops::RangeInclusive<u32> = 6..=1000;
/// How thick a link is unless a person says otherwise, in millimetres.
const THICKNESS: f64 = 4.;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Design {
    version: u32,
    pub has_gravity: bool,
    #[serde(default)]
    pub joints: Vec<Joint>,
    #[serde(default)]
    pub links: Vec<Link>,
    #[serde(default)]
    pub springs: Vec<Spring>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gears: Vec<Gears>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cams: Vec<Cam>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub racks: Vec<Rack>,
    #[serde(default)]
    pub plots: Vec<Plot>,
    #[serde(default)]
    pub sliders: Vec<Slider>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Joint {
    pub id: u32,
    pub name: String,
    pub at: Position,
    #[serde(default, skip_serializing_if = "Ground::is_free")]
    pub ground: Ground,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motor: Option<Motor>,
    #[serde(default)]
    pub is_traced: bool,
    /// The lowest and the highest angle, as `Hinge` measures it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<[f64; 2]>,
    /// How the motor moves between the limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<Motion>,
    /// The torque that it takes to turn the joint, in N·mm.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub friction: f64,
    /// The force that it takes to move the joint on its slider, in N.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub slider_friction: f64,
    /// The friction for each newton that the pin or the slider carries.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub coefficient: f64,
    /// How thick the pin is that rubs, in millimetres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_diameter: Option<f64>,
    /// The torque that the joint takes for its speed, in N·mm·s.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub drag: f64,
    /// The force that the slider takes for its speed, in N·s/m.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub slider_drag: f64,
}

impl Joint {
    pub fn pin_diameter(&self) -> f64 {
        self.pin_diameter.unwrap_or(PIN_DIAMETER)
    }

    pub fn turns_with_friction(&self) -> bool {
        self.friction > 0. || self.coefficient > 0. || self.drag > 0.
    }

    pub fn slides_with_friction(&self) -> bool {
        self.slider_friction > 0. || self.coefficient > 0. || self.slider_drag > 0.
    }
}

/// How a joint is held by the ground.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ground {
    #[default]
    Free,
    Fixed,
    /// The joint moves along a line through its first position.
    Slider {
        angle: f64,
    },
}

impl Ground {
    fn is_free(&self) -> bool {
        *self == Self::Free
    }
}

/// Turns a link around a joint that is fixed to the ground.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Motor {
    pub link: u32,
    /// Turns per minute. Positive is counterclockwise.
    pub speed: f64,
}

/// A rigid part between two or more joints.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub id: u32,
    pub name: String,
    pub joints: Vec<u32>,
    /// Follows from the size if it is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mass: Option<f64>,
    /// How far it reaches out of the plane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thickness: Option<f64>,
}

impl Link {
    pub fn thickness(&self) -> f64 {
        self.thickness.unwrap_or(THICKNESS)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Spring {
    pub id: u32,
    pub name: String,
    pub joints: [u32; 2],
    /// In N/mm.
    pub stiffness: f64,
    /// The length at which it does not pull or push.
    pub rest_length: f64,
    /// In N·s/mm.
    pub damping: f64,
}

/// Two toothed wheels that turn each other.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Gears {
    pub id: u32,
    pub name: String,
    /// The middles of the wheels, which keep their distance.
    pub joints: [u32; 2],
    /// The link that each wheel is fixed to, or none for the ground.
    pub links: [Option<u32>; 2],
    pub teeth: [u32; 2],
    /// Whether the larger wheel is a ring around the smaller one.
    #[serde(default)]
    pub is_internal: bool,
}

/// A disc that turns with a link and lifts a roller.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cam {
    pub id: u32,
    pub name: String,
    pub joint: u32,
    pub link: u32,
    /// The joint in the middle of the roller. It starts at the lowest place.
    pub follower: u32,
    /// The radius of the roller.
    pub roller: f64,
    pub lift: f64,
    /// How far the cam turns for the rise, the rest at the top, and the fall.
    pub angles: [f64; 3],
    /// Points of a profile that a person drew: shares of the turn and of the
    /// lift. It takes the place of the angles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profile: Vec<CurvePoint>,
}

/// A bar with teeth that a wheel moves along, or that a wheel rolls on.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rack {
    pub id: u32,
    pub name: String,
    /// The middle of the wheel.
    pub joint: u32,
    /// The link that turns with the wheel.
    pub link: u32,
    /// The link with the teeth, which go from one of its ends to the other.
    pub bar: u32,
    /// How many teeth the wheel has.
    pub teeth: u32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plot {
    pub item: u32,
    pub quantity: Quantity,
    /// How much time it shows.
    pub seconds: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Quantity {
    X,
    Y,
    Speed,
    Acceleration,
    Force,
    Torque,
    Angle,
    AngularSpeed,
    Length,
}

impl Quantity {
    pub fn name(self) -> &'static str {
        match self {
            Self::X => "X",
            Self::Y => "Y",
            Self::Speed => "Speed",
            Self::Acceleration => "Acceleration",
            Self::Force => "Force",
            Self::Torque => "Motor Torque",
            Self::Angle => "Angle",
            Self::AngularSpeed => "Angular Speed",
            Self::Length => "Length",
        }
    }

    /// Values are in units without a prefix, except for degrees.
    pub fn unit(self) -> &'static str {
        match self {
            Self::X | Self::Y | Self::Length => "m",
            Self::Speed => "m/s",
            Self::Acceleration => "m/s²",
            Self::Force => "N",
            Self::Torque => "N·m",
            Self::Angle => "°",
            Self::AngularSpeed => "°/s",
        }
    }
}

/// Moves a value of an item between two limits.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Slider {
    pub item: u32,
    pub row: usize,
    pub lowest: f64,
    pub highest: f64,
}

/// Whether there is room between two angles, but less than a whole turn.
pub fn are_limits([lowest, highest]: [f64; 2]) -> bool {
    lowest.is_finite() && highest.is_finite() && lowest < highest && highest - lowest < 360.
}

impl Default for Design {
    fn default() -> Self {
        Self {
            version: VERSION,
            has_gravity: true,
            joints: Vec::new(),
            links: Vec::new(),
            springs: Vec::new(),
            gears: Vec::new(),
            cams: Vec::new(),
            racks: Vec::new(),
            plots: Vec::new(),
            sliders: Vec::new(),
        }
    }
}

impl Design {
    pub fn read(text: &str) -> Result<Self> {
        let design: Self = serde_json::from_str(text)
            .map_err(|error| format!("The file is not a mechanism: {error}"))?;
        design.check()?;
        Ok(design)
    }

    pub fn write(&self) -> Result<String> {
        let text = serde_json::to_string_pretty(self).map_err(|error| error.to_string())?;
        Ok(text + "\n")
    }

    pub fn check(&self) -> Result<()> {
        if self.version != VERSION {
            return Err(format!(
                "The file has version {}, but this simulator reads version {VERSION}.",
                self.version
            ));
        }
        let mut ids = HashSet::new();
        if let Some(id) = self.ids().find(|id| !ids.insert(*id)) {
            return Err(format!("Two items have the number {id}."));
        }
        for joint in &self.joints {
            let angle = match joint.ground {
                Ground::Slider { angle } => angle,
                Ground::Free | Ground::Fixed => 0.,
            };
            let speed = joint.motor.map_or(0., |motor| motor.speed);
            if ![joint.at[0], joint.at[1], angle, speed]
                .iter()
                .all(|number| number.is_finite())
            {
                return Err(format!("Joint {} has a wrong number.", joint.name));
            }
            let frictions = [
                joint.friction,
                joint.slider_friction,
                joint.coefficient,
                joint.drag,
                joint.slider_drag,
                joint.pin_diameter(),
            ];
            if !frictions.iter().all(|friction| is_size(*friction)) {
                return Err(format!("The friction of joint {} is wrong.", joint.name));
            }
            if joint.limits.is_some_and(|limits| !are_limits(limits)) {
                return Err(format!("The limits of joint {} are wrong.", joint.name));
            }
            if let Some(motion) = &joint.motion {
                let wrong = |error| format!("The motion of joint {} is wrong: {error}", joint.name);
                motion.check().map_err(wrong)?;
            }
            if let Some(motor) = joint.motor {
                let is_on_link = self
                    .link(motor.link)
                    .is_some_and(|link| link.joints.contains(&joint.id));
                if joint.ground != Ground::Fixed || !is_on_link {
                    return Err(format!("The motor at joint {} turns nothing.", joint.name));
                }
            }
        }
        for link in &self.links {
            let distinct: HashSet<_> = link.joints.iter().collect();
            if distinct.len() != link.joints.len() || link.joints.len() < 2 {
                return Err(format!("{} needs two different joints.", link.name));
            }
            self.check_joints(&link.name, &link.joints)?;
            if link.mass.is_some_and(|mass| !is_positive(mass)) {
                return Err(format!("The mass of {} is wrong.", link.name));
            }
            if link
                .thickness
                .is_some_and(|thickness| !is_positive(thickness))
            {
                return Err(format!("The thickness of {} is wrong.", link.name));
            }
        }
        for spring in &self.springs {
            self.check_joints(&spring.name, &spring.joints)?;
            let is_right = spring.joints[0] != spring.joints[1]
                && is_positive(spring.stiffness)
                && is_size(spring.rest_length)
                && is_size(spring.damping);
            if !is_right {
                return Err(format!("{} has a wrong value.", spring.name));
            }
        }
        for gears in &self.gears {
            self.check_gears(gears)?;
        }
        for cam in &self.cams {
            self.check_cam(cam)?;
        }
        for rack in &self.racks {
            self.check_rack(rack)?;
        }
        for plot in &self.plots {
            if !ids.contains(&plot.item) || !is_positive(plot.seconds) {
                return Err("A plot shows nothing.".into());
            }
        }
        for slider in &self.sliders {
            let is_right = slider.lowest.is_finite()
                && slider.highest.is_finite()
                && slider.lowest < slider.highest;
            if !ids.contains(&slider.item) || !is_right {
                return Err("A slider moves nothing.".into());
            }
        }
        Ok(())
    }

    /// Whether something keeps the distance between two joints.
    pub fn are_held_apart(&self, joints: [u32; 2]) -> bool {
        let is_fixed = |id: u32| {
            self.joint(id)
                .is_some_and(|joint| joint.ground == Ground::Fixed)
        };
        joints.into_iter().all(is_fixed)
            || self
                .links_at(joints[0])
                .any(|link| link.joints.contains(&joints[1]))
    }

    pub fn check_gears(&self, gears: &Gears) -> Result<()> {
        let name = &gears.name;
        self.check_joints(name, &gears.joints)?;
        if self.length_of(gears.joints) <= 0. {
            return Err(format!("The wheels of {name} have the same middle."));
        }
        if !self.are_held_apart(gears.joints) {
            return Err(format!(
                "The middles of {name} have to be fixed to the ground, or connected by a link."
            ));
        }
        if gears.links[0] == gears.links[1] {
            return Err(format!("The wheels of {name} turn together."));
        }
        for (joint, link) in gears.joints.iter().zip(gears.links) {
            let is_right = match link {
                Some(link) => self
                    .link(link)
                    .is_some_and(|link| link.joints.contains(joint)),
                None => self
                    .joint(*joint)
                    .is_some_and(|joint| joint.ground == Ground::Fixed),
            };
            if !is_right {
                return Err(format!("A wheel of {name} is on nothing."));
            }
        }
        if !gears.teeth.iter().all(|teeth| TEETH.contains(teeth)) {
            let [least, most] = [TEETH.start(), TEETH.end()];
            return Err(format!("A wheel needs between {least} and {most} teeth."));
        }
        if gears.is_internal && gears.teeth[0] == gears.teeth[1] {
            return Err("A ring gear needs more teeth than the wheel inside it.".into());
        }
        Ok(())
    }

    pub fn check_cam(&self, cam: &Cam) -> Result<()> {
        let name = &cam.name;
        self.check_joints(name, &[cam.joint, cam.follower])?;
        let is_on = |joint: u32| {
            let link = self.link(cam.link);
            link.is_some_and(|link| link.joints.contains(&joint))
        };
        if !is_on(cam.joint) || is_on(cam.follower) || self.links_at(cam.follower).count() == 0 {
            return Err(format!(
                "{name} needs a link to turn it and another to lift."
            ));
        }
        if !is_positive(cam.roller) || !is_positive(cam.lift) {
            return Err(format!("{name} has a wrong size."));
        }
        if self.length_of([cam.joint, cam.follower]) <= cam.roller {
            return Err(format!("The roller of {name} is too large."));
        }
        if !cam.profile.is_empty() {
            return check_points(&cam.profile)
                .map_err(|error| format!("The profile of {name} is wrong: {error}"));
        }
        let [rise, rest, fall] = cam.angles;
        let is_round =
            is_positive(rise) && is_size(rest) && is_positive(fall) && rise + rest + fall <= 360.;
        if !is_round {
            return Err(format!(
                "The rise and the fall of {name} need some of its turn, and all of it is 360°."
            ));
        }
        Ok(())
    }

    /// The ends of the teeth of a rack: the joints that are farthest apart.
    pub fn ends_of_bar(&self, bar: u32) -> Option<[usize; 2]> {
        base_of(&self.indices(&self.link(bar)?.joints), &self.positions())
    }

    pub fn check_rack(&self, rack: &Rack) -> Result<()> {
        let name = &rack.name;
        self.check_joints(name, &[rack.joint])?;
        let is_on = |link: u32| {
            let link = self.link(link);
            link.is_some_and(|link| link.joints.contains(&rack.joint))
        };
        if !is_on(rack.link) || is_on(rack.bar) {
            return Err(format!("{name} needs a link to turn its wheel."));
        }
        let ends = self.ends_of_bar(rack.bar);
        let ends = ends.ok_or(format!("{name} has no bar."))?;
        let [one, other] = ends.map(|joint| self.joints[joint].at);
        let along = mesh::direction(one, other);
        let is_along = |ground: Ground| match ground {
            Ground::Slider { angle } => (angle.to_radians() - along).sin().abs() < PARALLEL,
            Ground::Free | Ground::Fixed => false,
        };
        let ends = ends.map(|joint| self.joints[joint].ground);
        let middle = self.joint(rack.joint).map(|joint| joint.ground);
        let slides = middle == Some(Ground::Fixed) && ends.into_iter().all(is_along);
        let is_rolled_on = middle.is_some_and(is_along) && ends == [Ground::Fixed; 2];
        if !slides && !is_rolled_on {
            return Err(format!(
                "Both ends of {name} have to slide along it past a fixed wheel, or be fixed while \
                 the wheel slides along."
            ));
        }
        if mesh::Bar::of(self, rack).is_none() {
            return Err(format!("The wheel of {name} is on the bar."));
        }
        if !TEETH.contains(&rack.teeth) {
            let [least, most] = [TEETH.start(), TEETH.end()];
            return Err(format!("A wheel needs between {least} and {most} teeth."));
        }
        Ok(())
    }

    fn check_joints(&self, name: &str, joints: &[u32]) -> Result<()> {
        if joints.iter().all(|id| self.joint(*id).is_some()) {
            return Ok(());
        }
        Err(format!("{name} is at a joint that does not exist."))
    }

    fn ids(&self) -> impl Iterator<Item = u32> {
        let joints = self.joints.iter().map(|joint| joint.id);
        let links = self.links.iter().map(|link| link.id);
        let springs = self.springs.iter().map(|spring| spring.id);
        let gears = self.gears.iter().map(|gears| gears.id);
        let cams = self.cams.iter().map(|cam| cam.id);
        let racks = self.racks.iter().map(|rack| rack.id);
        let items = joints.chain(links).chain(springs);
        items.chain(gears).chain(cams).chain(racks)
    }

    /// Numbers are not used again while the item with the highest one exists.
    pub fn next_id(&self) -> u32 {
        self.ids().max().map_or(1, |id| id + 1)
    }

    pub fn item_count(&self) -> usize {
        self.ids().count()
    }

    pub fn has(&self, id: u32) -> bool {
        self.ids().any(|other| other == id)
    }

    pub fn joint(&self, id: u32) -> Option<&Joint> {
        self.joints.iter().find(|joint| joint.id == id)
    }

    pub fn joint_mut(&mut self, id: u32) -> Option<&mut Joint> {
        self.joints.iter_mut().find(|joint| joint.id == id)
    }

    pub fn joint_index(&self, id: u32) -> Option<usize> {
        self.joints.iter().position(|joint| joint.id == id)
    }

    /// The places of joints in the list, for joints that are known to exist.
    pub fn indices(&self, joints: &[u32]) -> Vec<usize> {
        joints
            .iter()
            .filter_map(|id| self.joint_index(*id))
            .collect()
    }

    pub fn link(&self, id: u32) -> Option<&Link> {
        self.links.iter().find(|link| link.id == id)
    }

    pub fn link_mut(&mut self, id: u32) -> Option<&mut Link> {
        self.links.iter_mut().find(|link| link.id == id)
    }

    pub fn spring(&self, id: u32) -> Option<&Spring> {
        self.springs.iter().find(|spring| spring.id == id)
    }

    pub fn spring_mut(&mut self, id: u32) -> Option<&mut Spring> {
        self.springs.iter_mut().find(|spring| spring.id == id)
    }

    pub fn gears(&self, id: u32) -> Option<&Gears> {
        self.gears.iter().find(|gears| gears.id == id)
    }

    pub fn gears_mut(&mut self, id: u32) -> Option<&mut Gears> {
        self.gears.iter_mut().find(|gears| gears.id == id)
    }

    pub fn cam(&self, id: u32) -> Option<&Cam> {
        self.cams.iter().find(|cam| cam.id == id)
    }

    pub fn cam_mut(&mut self, id: u32) -> Option<&mut Cam> {
        self.cams.iter_mut().find(|cam| cam.id == id)
    }

    pub fn rack(&self, id: u32) -> Option<&Rack> {
        self.racks.iter().find(|rack| rack.id == id)
    }

    pub fn rack_mut(&mut self, id: u32) -> Option<&mut Rack> {
        self.racks.iter_mut().find(|rack| rack.id == id)
    }

    pub fn links_at(&self, joint: u32) -> impl Iterator<Item = &Link> {
        self.links
            .iter()
            .filter(move |link| link.joints.contains(&joint))
    }

    pub fn motors(&self) -> impl Iterator<Item = (usize, Motor)> {
        let motor = |(index, joint): (usize, &Joint)| Some((index, joint.motor?));
        self.joints.iter().enumerate().filter_map(motor)
    }

    pub fn positions(&self) -> Vec<Position> {
        self.joints.iter().map(|joint| joint.at).collect()
    }

    pub fn length_of(&self, joints: [u32; 2]) -> f64 {
        match joints.map(|id| self.joint(id)) {
            [Some(one), Some(other)] => distance(one.at, other.at),
            _ => 0.,
        }
    }

    /// The bars that give a link its mass: one for each side.
    pub fn sides(&self, link: &Link) -> Vec<[Position; 2]> {
        let corners: Vec<_> = link
            .joints
            .iter()
            .filter_map(|id| Some(self.joint(*id)?.at))
            .collect();
        let count = match corners.len() {
            0 | 1 => 0,
            2 => 1,
            count => count,
        };
        (0..count)
            .map(|index| [corners[index], corners[(index + 1) % corners.len()]])
            .collect()
    }

    /// The mass in grams.
    pub fn mass(&self, link: &Link) -> f64 {
        link.mass.unwrap_or_else(|| {
            let discs = mesh::discs(self, link.id);
            self.bar_mass(link)
                + discs
                    .iter()
                    .map(|disc| Self::disc_mass(link, disc))
                    .sum::<f64>()
        })
    }

    /// What the bars of a link would weigh, in grams.
    pub fn bar_mass(&self, link: &Link) -> f64 {
        let sides = self.sides(link);
        let length: f64 = sides
            .iter()
            .map(|[one, other]| distance(*one, *other))
            .sum();
        length.max(1.) * link.thickness() * GRAMS_PER_SQUARE_MILLIMETRE
    }

    pub fn disc_mass(link: &Link, disc: &mesh::Disc) -> f64 {
        disc.area() * link.thickness() * GRAMS_PER_CUBIC_MILLIMETRE
    }

    /// Removes items, and all that cannot be without them.
    pub fn remove(&mut self, ids: &[u32]) {
        self.joints.retain(|joint| !ids.contains(&joint.id));
        for link in &mut self.links {
            link.joints.retain(|joint| !ids.contains(joint));
        }
        self.links
            .retain(|link| !ids.contains(&link.id) && link.joints.len() >= 2);
        let is_held = |id: &u32| !ids.contains(id);
        self.springs
            .retain(|spring| is_held(&spring.id) && spring.joints.iter().all(is_held));
        self.gears.retain(|gears| is_held(&gears.id));
        self.cams.retain(|cam| is_held(&cam.id));
        self.racks.retain(|rack| is_held(&rack.id));
        // A joint that was only there for what is removed goes with it.
        let used: HashSet<_> = self
            .links
            .iter()
            .flat_map(|link| link.joints.iter().copied())
            .chain(self.springs.iter().flat_map(|spring| spring.joints))
            .collect();
        self.joints
            .retain(|joint| used.contains(&joint.id) || joint.ground != Ground::Free);
        self.drop_loose();
    }

    /// Removes gears, cams, racks, motors, plots, and sliders without the item they belong to.
    pub fn drop_loose(&mut self) {
        let mut gears = std::mem::take(&mut self.gears);
        gears.retain(|gears| self.check_gears(gears).is_ok());
        self.gears = gears;
        let mut cams = std::mem::take(&mut self.cams);
        cams.retain(|cam| self.check_cam(cam).is_ok());
        self.cams = cams;
        let mut racks = std::mem::take(&mut self.racks);
        racks.retain(|rack| self.check_rack(rack).is_ok());
        self.racks = racks;
        let links = &self.links;
        for joint in &mut self.joints {
            let turns = |motor: &Motor| {
                let mut links = links.iter().filter(|link| link.id == motor.link);
                links.any(|link| link.joints.contains(&joint.id))
            };
            let is_fixed = joint.ground == Ground::Fixed;
            joint.motor = joint.motor.filter(|motor| is_fixed && turns(motor));
            if joint.motor.is_none() {
                joint.motion = None;
            }
        }
        let ids: HashSet<_> = self.ids().collect();
        let motors: HashSet<_> = self
            .joints
            .iter()
            .filter(|joint| joint.motor.is_some())
            .map(|joint| joint.id)
            .collect();
        self.plots.retain(|plot| {
            let is_measured = plot.quantity != Quantity::Torque || motors.contains(&plot.item);
            ids.contains(&plot.item) && is_measured
        });
        self.sliders.retain(|slider| ids.contains(&slider.item));
    }
}

fn is_zero(number: &f64) -> bool {
    *number == 0.
}

/// Whether a number can be a size that may also be nothing.
fn is_size(number: f64) -> bool {
    number.is_finite() && number >= 0.
}

fn is_positive(number: f64) -> bool {
    number.is_finite() && number > 0.
}

pub fn distance([x, y]: Position, [other_x, other_y]: Position) -> f64 {
    (other_x - x).hypot(other_y - y)
}
