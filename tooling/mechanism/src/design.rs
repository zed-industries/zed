//! What a mechanism is made of, and how its file stores it.
//!
//! Lengths are in millimetres, angles in degrees, and masses in grams. The
//! positions of the joints are those at time zero, and give the links their
//! lengths.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::motion::Motion;

pub type Result<T> = std::result::Result<T, String>;
pub type Position = [f64; 2];

const VERSION: u32 = 1;
/// The mass of a link for each square millimetre of its side: aluminium, 14 mm
/// wide.
const GRAMS_PER_SQUARE_MILLIMETRE: f64 = 0.0378;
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

    fn check(&self) -> Result<()> {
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
                && [spring.rest_length, spring.damping]
                    .iter()
                    .all(|number| number.is_finite() && *number >= 0.);
            if !is_right {
                return Err(format!("{} has a wrong value.", spring.name));
            }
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
        joints.chain(links).chain(springs)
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
            let sides = self.sides(link);
            let length: f64 = sides
                .iter()
                .map(|[one, other]| distance(*one, *other))
                .sum();
            length.max(1.) * link.thickness() * GRAMS_PER_SQUARE_MILLIMETRE
        })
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

    /// Removes motors, plots, and sliders without the item they belong to.
    pub fn drop_loose(&mut self) {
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

fn is_positive(number: f64) -> bool {
    number.is_finite() && number > 0.
}

pub fn distance([x, y]: Position, [other_x, other_y]: Position) -> f64 {
    (other_x - x).hypot(other_y - y)
}
