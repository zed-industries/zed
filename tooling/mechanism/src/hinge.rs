//! The angle of a joint, and the limits that a person sets for it.
//!
//! At a joint that is fixed to the ground, it is the angle of a link from a
//! level line. Elsewhere it is the angle from the first link to the second.
//! Angles are in degrees and counterclockwise.

use crate::design::{Design, Ground, Position};

/// How far a joint may pass its limits, because solving leaves small errors.
pub const EXACT: f64 = 1e-3;
/// How far it may pass them while forces push it.
pub const PUSHED: f64 = 1.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hinge {
    pub joint: usize,
    /// The place of the first link, which is missing if the ground is there.
    pub base: Option<usize>,
    pub link: usize,
    /// The joints that the links lead to.
    base_end: Option<usize>,
    link_end: usize,
    /// Whether a motor turns the link.
    pub is_driven: bool,
    pub limits: Option<[f64; 2]>,
}

impl Hinge {
    pub fn of(design: &Design, joint: usize) -> Option<Self> {
        let hinge = design.joints.get(joint)?;
        let mut links = (0..design.links.len())
            .filter(|link| design.links[*link].joints.contains(&hinge.id))
            .collect::<Vec<_>>()
            .into_iter();
        let end_of = |link: usize| {
            let mut joints = design.links[link].joints.iter();
            design.joint_index(*joints.find(|joint| **joint != hinge.id)?)
        };
        let driven = hinge
            .motor
            .and_then(|motor| design.links.iter().position(|link| link.id == motor.link));
        let (base, link) = if hinge.ground == Ground::Fixed {
            (None, driven.or_else(|| links.next())?)
        } else {
            (Some(links.next()?), links.next()?)
        };
        Some(Self {
            joint,
            base,
            link,
            base_end: match base {
                Some(base) => Some(end_of(base)?),
                None => None,
            },
            link_end: end_of(link)?,
            is_driven: driven.is_some(),
            limits: hinge.limits,
        })
    }

    pub fn all(design: &Design) -> impl Iterator<Item = Self> {
        (0..design.joints.len()).filter_map(|joint| Self::of(design, joint))
    }

    /// The direction from which the angle counts.
    pub fn start(&self, joints: &[Position]) -> f64 {
        self.base_end.map_or(0., |end| self.direction(end, joints))
    }

    fn direction(&self, end: usize, joints: &[Position]) -> f64 {
        let [from, to] = [joints[self.joint], joints[end]];
        (to[1] - from[1]).atan2(to[0] - from[0]).to_degrees()
    }

    /// The angle, in the turn that has the limits in its middle.
    pub fn angle(&self, joints: &[Position]) -> f64 {
        let angle = self.direction(self.link_end, joints) - self.start(joints);
        let middle = self
            .limits
            .map_or(180., |[lowest, highest]| (lowest + highest) / 2.);
        let from_middle = angle - middle;
        middle + from_middle - 360. * (from_middle / 360.).round()
    }

    pub fn is_within(&self, joints: &[Position], slack: f64) -> bool {
        self.limits.is_none_or(|[lowest, highest]| {
            let angle = self.angle(joints);
            angle >= lowest - slack && angle <= highest + slack
        })
    }

    /// The limits as turns from the positions of the design. They are missing
    /// if the joint does not start between them.
    pub fn turns(&self, design: &Design) -> Option<[f64; 2]> {
        let start = design.positions();
        let [lowest, highest] = self.limits?;
        let angle = self.angle(&start);
        self.is_within(&start, EXACT)
            .then_some([(lowest - angle).min(0.), (highest - angle).max(0.)])
    }
}

/// The first joint that is not between its limits.
pub fn outside(design: &Design, joints: &[Position], slack: f64) -> Option<usize> {
    let mut hinges = Hinge::all(design);
    hinges
        .find(|hinge| !hinge.is_within(joints, slack))
        .map(|hinge| hinge.joint)
}
