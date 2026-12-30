//! The values of an item that a person can change, as numbered rows.

use serde::Serialize;

use crate::{
    design::{Design, Gears, Ground, Joint, Rack, Result, are_limits},
    hinge::Hinge,
    mechanism::set_length,
};

const NAME: usize = 0;
const X: usize = 1;
const Y: usize = 2;
const GROUND: usize = 3;
const SLIDER_ANGLE: usize = 4;
const MOTOR_SPEED: usize = 5;
const MOTOR_LINK: usize = 6;
const TRACE: usize = 7;
const MASS: usize = 8;
const THICKNESS: usize = 9;
const LIMITED: usize = 13;
const LOWEST: usize = 14;
const HIGHEST: usize = 15;
const MOST_ACCELERATION: usize = 16;
const MOST_TORQUE: usize = 17;
/// The first of three rows for the sides of a link.
pub const LENGTH: usize = 10;
const STIFFNESS: usize = 20;
const REST_LENGTH: usize = 21;
const DAMPING: usize = 22;
const FRICTION: usize = 18;
const SLIDER_FRICTION: usize = 19;
const TEETH: [usize; 2] = [23, 24];
const WHEEL_LINKS: [usize; 2] = [25, 26];
const RING: usize = 27;
const LIFT: usize = 28;
const ROLLER: usize = 29;
/// The rise, the rest at the top, and the fall.
const CAM_ANGLES: [usize; 3] = [30, 31, 32];
const COEFFICIENT: usize = 33;
const PIN_DIAMETER: usize = 34;
const DRAG: usize = 35;
const SLIDER_DRAG: usize = 36;
const RACK_TEETH: usize = 37;

/// How far a joint can turn each way when its limits are switched on.
const FIRST_LIMIT: f64 = 45.;

const NO_LIMIT: &str = "No limit";

const GROUNDS: [&str; 3] = ["Free", "Fixed", "Slider"];

#[derive(Debug, PartialEq, Serialize)]
pub struct Value {
    pub row: usize,
    pub name: String,
    #[serde(flatten)]
    pub kind: Row,
    pub can_slide: bool,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Row {
    Text { text: String },
    Switch { is_on: bool },
    Choice { choices: Vec<String>, chosen: usize },
}

/// The pairs of joints whose distances give a link its shape.
pub fn sides(joints: usize) -> &'static [[usize; 2]] {
    match joints {
        2 => &[[0, 1]],
        3 => &[[0, 1], [1, 2], [2, 0]],
        _ => &[],
    }
}

/// A number with no more digits than it needs.
pub fn rounded(value: f64) -> String {
    let text = format!("{value:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" {
        "0".into()
    } else {
        text.into()
    }
}

pub fn name(design: &Design, id: u32) -> Option<String> {
    let joint = design
        .joint(id)
        .map(|joint| format!("Joint {}", joint.name));
    let link = || design.link(id).map(|link| link.name.clone());
    let spring = || design.spring(id).map(|spring| spring.name.clone());
    let gears = || design.gears(id).map(|gears| gears.name.clone());
    let cam = || design.cam(id).map(|cam| cam.name.clone());
    joint
        .or_else(link)
        .or_else(spring)
        .or_else(gears)
        .or_else(cam)
        .or_else(|| design.rack(id).map(|rack| rack.name.clone()))
}

/// The number in a row, without its unit.
pub fn number(design: &Design, id: u32, row: usize) -> Option<f64> {
    if let Some(joint) = design.joint(id) {
        return match row {
            X => Some(joint.at[0]),
            Y => Some(joint.at[1]),
            SLIDER_ANGLE => match joint.ground {
                Ground::Slider { angle } => Some(angle),
                Ground::Free | Ground::Fixed => None,
            },
            MOTOR_SPEED => joint.motor.map(|motor| motor.speed),
            LOWEST => joint.limits.map(|[lowest, _]| lowest),
            HIGHEST => joint.limits.map(|[_, highest]| highest),
            FRICTION => Some(joint.friction),
            SLIDER_FRICTION => Some(joint.slider_friction),
            COEFFICIENT => Some(joint.coefficient),
            PIN_DIAMETER => Some(joint.pin_diameter()),
            DRAG => Some(joint.drag),
            SLIDER_DRAG => Some(joint.slider_drag),
            _ => None,
        };
    }
    if let Some(link) = design.link(id) {
        if row == MASS {
            return Some(design.mass(link));
        }
        if row == THICKNESS {
            return Some(link.thickness());
        }
        let [one, other] = *sides(link.joints.len()).get(row.checked_sub(LENGTH)?)?;
        return Some(design.length_of([link.joints[one], link.joints[other]]));
    }
    if let Some(gears) = design.gears(id) {
        let side = TEETH.iter().position(|teeth| *teeth == row)?;
        return Some(f64::from(gears.teeth[side]));
    }
    if let Some(cam) = design.cam(id) {
        return match row {
            LIFT => Some(cam.lift),
            ROLLER => Some(cam.roller),
            _ => {
                let part = CAM_ANGLES.iter().position(|angle| *angle == row)?;
                Some(cam.angles[part])
            }
        };
    }
    if let Some(rack) = design.rack(id) {
        return (row == RACK_TEETH).then_some(f64::from(rack.teeth));
    }
    let spring = design.spring(id)?;
    match row {
        STIFFNESS => Some(spring.stiffness),
        REST_LENGTH => Some(spring.rest_length),
        DAMPING => Some(spring.damping),
        _ => None,
    }
}

/// The limits of a new slider for a value.
pub fn range(row: usize, value: f64) -> [f64; 2] {
    match row {
        X | Y => [value - 50., value + 50.],
        SLIDER_ANGLE => [-180., 180.],
        FRICTION | DRAG => [0., (value * 2.).max(100.)],
        SLIDER_FRICTION | SLIDER_DRAG => [0., (value * 2.).max(10.)],
        COEFFICIENT => [0., (value * 2.).max(0.5)],
        MOTOR_SPEED => {
            let most = value.abs().max(60.) * 2.;
            [-most, most]
        }
        _ => {
            let value = value.max(0.01);
            [value / 5., value * 2.]
        }
    }
}

pub fn of(design: &Design, id: u32) -> Vec<Value> {
    let text = |row: usize, name: &str, unit: &str| {
        let number = number(design, id, row).unwrap_or_default();
        let space = if unit.is_empty() || unit == "°" {
            ""
        } else {
            " "
        };
        Value {
            row,
            name: name.to_owned(),
            kind: Row::Text {
                text: format!("{}{space}{unit}", rounded(number)),
            },
            can_slide: true,
        }
    };
    let name = |name: &str| Value {
        row: NAME,
        name: "Name".into(),
        kind: Row::Text { text: name.into() },
        can_slide: false,
    };
    if let Some(joint) = design.joint(id) {
        let mut values = vec![
            name(&joint.name),
            text(X, "X", "mm"),
            text(Y, "Y", "mm"),
            Value {
                row: GROUND,
                name: "Ground".into(),
                kind: Row::Choice {
                    choices: GROUNDS.map(str::to_owned).to_vec(),
                    chosen: match joint.ground {
                        Ground::Free => 0,
                        Ground::Fixed => 1,
                        Ground::Slider { .. } => 2,
                    },
                },
                can_slide: false,
            },
        ];
        if matches!(joint.ground, Ground::Slider { .. }) {
            values.push(text(SLIDER_ANGLE, "Slider Angle", "°"));
        }
        if let Some(motor) = joint.motor {
            values.push(text(MOTOR_SPEED, "Motor Speed", "rpm"));
            let links: Vec<_> = design.links_at(id).collect();
            if links.len() > 1 {
                values.push(Value {
                    row: MOTOR_LINK,
                    name: "Motor Turns".into(),
                    kind: Row::Choice {
                        choices: links.iter().map(|link| link.name.clone()).collect(),
                        chosen: links
                            .iter()
                            .position(|link| link.id == motor.link)
                            .unwrap_or(0),
                    },
                    can_slide: false,
                });
            }
        }
        if design
            .joint_index(id)
            .and_then(|index| Hinge::of(design, index))
            .is_some()
        {
            values.push(Value {
                row: LIMITED,
                name: "Limit Angle".into(),
                kind: Row::Switch {
                    is_on: joint.limits.is_some(),
                },
                can_slide: false,
            });
            if joint.limits.is_some() {
                // A slider could push one limit past the other.
                for (row, name) in [(LOWEST, "Lowest Angle"), (HIGHEST, "Highest Angle")] {
                    values.push(Value {
                        can_slide: false,
                        ..text(row, name, "°")
                    });
                }
            }
            if joint.motor.is_some() {
                let motion = joint.motion.as_ref();
                let acceleration = motion.and_then(|motion| motion.most_acceleration);
                let torque = motion.and_then(|motion| motion.most_torque);
                let most = |row, name: &str, number: Option<f64>, unit: &str| Value {
                    row,
                    name: name.into(),
                    kind: Row::Text {
                        text: number.map_or(NO_LIMIT.into(), |number| {
                            format!("{}{unit}", rounded(number))
                        }),
                    },
                    can_slide: false,
                };
                if joint.limits.is_some() {
                    let name = "Max. Acceleration";
                    values.push(most(MOST_ACCELERATION, name, acceleration, "°/s²"));
                }
                values.push(most(MOST_TORQUE, "Max. Torque", torque, " mN·m"));
            }
        }
        if design.links_at(id).next().is_some() {
            values.extend(friction_values(joint, text));
        }
        values.push(Value {
            row: TRACE,
            name: "Draw Path".into(),
            kind: Row::Switch {
                is_on: joint.is_traced,
            },
            can_slide: false,
        });
        return values;
    }
    if let Some(link) = design.link(id) {
        let mut values = vec![name(&link.name)];
        let joint_name = |index: usize| {
            let joint = design.joint(link.joints[index]);
            joint.map_or("", |joint| joint.name.as_str())
        };
        for (index, [one, other]) in sides(link.joints.len()).iter().enumerate() {
            let side = format!("Length {}–{}", joint_name(*one), joint_name(*other));
            values.push(text(LENGTH + index, &side, "mm"));
        }
        values.push(text(THICKNESS, "Thickness", "mm"));
        values.push(text(MASS, "Mass", "g"));
        return values;
    }
    if let Some(gears) = design.gears(id) {
        return gear_values(design, gears);
    }
    if let Some(cam) = design.cam(id) {
        let fixed = |row: usize, title: &str, unit: &str| Value {
            can_slide: false,
            ..text(row, title, unit)
        };
        let mut values = vec![
            name(&cam.name),
            text(LIFT, "Lift", "mm"),
            text(ROLLER, "Roller Radius", "mm"),
        ];
        if cam.profile.is_empty() {
            values.extend([
                fixed(CAM_ANGLES[0], "Rises For", "°"),
                fixed(CAM_ANGLES[1], "Rests For", "°"),
                fixed(CAM_ANGLES[2], "Falls For", "°"),
            ]);
        }
        return values;
    }
    if let Some(rack) = design.rack(id) {
        let teeth = Value {
            can_slide: false,
            ..text(RACK_TEETH, "Teeth of the Wheel", "")
        };
        return vec![name(&rack.name), teeth];
    }
    let Some(spring) = design.spring(id) else {
        return Vec::new();
    };
    vec![
        name(&spring.name),
        text(STIFFNESS, "Stiffness", "N/mm"),
        text(REST_LENGTH, "Rest Length", "mm"),
        text(DAMPING, "Damping", "N·s/mm"),
    ]
}

fn friction_values(joint: &Joint, text: impl Fn(usize, &str, &str) -> Value) -> Vec<Value> {
    let is_slider = matches!(joint.ground, Ground::Slider { .. });
    let mut values = vec![text(FRICTION, "Constant Friction", "mN·m")];
    if is_slider {
        values.push(text(SLIDER_FRICTION, "Sliding Friction", "N"));
    }
    values.push(text(COEFFICIENT, "Friction Coefficient", ""));
    if joint.coefficient > 0. {
        values.push(text(PIN_DIAMETER, "Pin Diameter", "mm"));
    }
    values.push(text(DRAG, "Viscous Friction", "mN·m·s"));
    if is_slider {
        values.push(text(SLIDER_DRAG, "Viscous Sliding", "N·s/m"));
    }
    values
}

/// The links at the middle of a wheel that it can turn with. The ground is
/// missing.
fn links_of_wheel(design: &Design, gears: &Gears, side: usize) -> Vec<Option<u32>> {
    let joint = gears.joints[side];
    let links = design.links_at(joint).map(|link| Some(link.id));
    let is_fixed = design
        .joint(joint)
        .is_some_and(|joint| joint.ground == Ground::Fixed);
    links.chain(is_fixed.then_some(None)).collect()
}

fn gear_values(design: &Design, gears: &Gears) -> Vec<Value> {
    let mut values = vec![Value {
        row: NAME,
        name: "Name".into(),
        kind: Row::Text {
            text: gears.name.clone(),
        },
        can_slide: false,
    }];
    let names = gears.joints.map(|id| {
        let joint = design.joint(id);
        joint.map_or("", |joint| joint.name.as_str())
    });
    for side in [0, 1] {
        values.push(Value {
            row: TEETH[side],
            name: format!("Teeth at {}", names[side]),
            kind: Row::Text {
                text: gears.teeth[side].to_string(),
            },
            can_slide: false,
        });
    }
    for side in [0, 1] {
        let links = links_of_wheel(design, gears, side);
        let title = |id: &Option<u32>| {
            let link = id.and_then(|id| design.link(id));
            link.map_or("Ground".into(), |link| link.name.clone())
        };
        let chosen = links.iter().position(|link| *link == gears.links[side]);
        values.push(Value {
            row: WHEEL_LINKS[side],
            name: format!("Wheel at {} Turns With", names[side]),
            kind: Row::Choice {
                choices: links.iter().map(title).collect(),
                chosen: chosen.unwrap_or(0),
            },
            can_slide: false,
        });
    }
    values.push(Value {
        row: RING,
        name: "Larger One Is a Ring".into(),
        kind: Row::Switch {
            is_on: gears.is_internal,
        },
        can_slide: false,
    });
    values
}

fn set_gears(design: &mut Design, id: u32, row: usize, text: &str) -> Result<()> {
    let mut gears = design.gears(id).cloned().ok_or("The gears do not exist.")?;
    if let Some(side) = TEETH.iter().position(|teeth| *teeth == row) {
        gears.teeth[side] = parse(text)?.round().max(0.) as u32;
    } else if let Some(side) = WHEEL_LINKS.iter().position(|links| *links == row) {
        let index: usize = text.parse().map_err(|_| "There is no such choice.")?;
        let links = links_of_wheel(design, &gears, side);
        gears.links[side] = *links.get(index).ok_or("There is no such choice.")?;
    } else if row == RING {
        gears.is_internal = text == "1";
        if gears.is_internal && gears.teeth[0] == gears.teeth[1] {
            gears.teeth[1] *= 2;
        }
    } else {
        return Err("The gears have no such value.".into());
    }
    design.check_gears(&gears)?;
    if let Some(changed) = design.gears_mut(id) {
        *changed = gears;
    }
    Ok(())
}

fn set_cam(design: &mut Design, id: u32, row: usize, text: &str) -> Result<()> {
    let mut cam = design.cam(id).cloned().ok_or("The cam does not exist.")?;
    let number = parse(text)?;
    match row {
        LIFT => cam.lift = above_zero(number, "lift")?,
        ROLLER => cam.roller = above_zero(number, "roller")?,
        _ => {
            let part = CAM_ANGLES.iter().position(|angle| *angle == row);
            cam.angles[part.ok_or("The cam has no such value.")?] = number;
        }
    }
    design.check_cam(&cam)?;
    if let Some(changed) = design.cam_mut(id) {
        *changed = cam;
    }
    Ok(())
}

fn set_rack(design: &mut Design, id: u32, row: usize, text: &str) -> Result<()> {
    if row != RACK_TEETH {
        return Err("The rack has no such value.".into());
    }
    let rack = design.rack(id).ok_or("The rack does not exist.")?;
    let rack = Rack {
        teeth: parse(text)?.round().max(0.) as u32,
        ..rack.clone()
    };
    design.check_rack(&rack)?;
    if let Some(changed) = design.rack_mut(id) {
        *changed = rack;
    }
    Ok(())
}

/// Reads a number that may have its unit behind it.
pub fn parse(text: &str) -> Result<f64> {
    let digits = text
        .trim()
        .trim_end_matches(|letter: char| !letter.is_ascii_digit() && letter != '.')
        .replace(',', ".");
    let number: f64 = digits
        .parse()
        .map_err(|_| format!("“{}” is not a number.", text.trim()))?;
    if number.is_finite() && number.abs() < 1e7 {
        Ok(number)
    } else {
        Err(format!("{number} is too large."))
    }
}

pub fn above_zero(number: f64, name: &str) -> Result<f64> {
    if number > 0. {
        return Ok(number);
    }
    Err(format!("The {name} has to be more than zero."))
}

pub fn set(design: &mut Design, id: u32, row: usize, text: &str) -> Result<()> {
    if row == NAME {
        let name = text.trim().to_owned();
        if name.is_empty() {
            return Err("The name is empty.".into());
        }
        if let Some(joint) = design.joint_mut(id) {
            joint.name = name;
        } else if let Some(link) = design.link_mut(id) {
            link.name = name;
        } else if let Some(spring) = design.spring_mut(id) {
            spring.name = name;
        } else if let Some(gears) = design.gears_mut(id) {
            gears.name = name;
        } else if let Some(cam) = design.cam_mut(id) {
            cam.name = name;
        } else if let Some(rack) = design.rack_mut(id) {
            rack.name = name;
        }
        return Ok(());
    }
    if design.gears(id).is_some() {
        return set_gears(design, id, row, text);
    }
    if design.cam(id).is_some() {
        return set_cam(design, id, row, text);
    }
    if design.rack(id).is_some() {
        return set_rack(design, id, row, text);
    }
    if design.link(id).is_some() {
        let number = parse(text)?;
        if row == MASS {
            let mass = above_zero(number, "mass")?;
            if let Some(link) = design.link_mut(id) {
                link.mass = Some(mass);
            }
            return Ok(());
        }
        if row == THICKNESS {
            let thickness = above_zero(number, "thickness")?;
            if let Some(link) = design.link_mut(id) {
                link.thickness = Some(thickness);
            }
            return Ok(());
        }
        let side = row
            .checked_sub(LENGTH)
            .ok_or("The link has no such value.")?;
        return set_length(design, id, side, above_zero(number, "length")?);
    }
    if let Some(spring) = design.spring_mut(id) {
        let number = parse(text)?;
        match row {
            STIFFNESS => spring.stiffness = above_zero(number, "stiffness")?,
            REST_LENGTH if number >= 0. => spring.rest_length = number,
            DAMPING if number >= 0. => spring.damping = number,
            _ => return Err("The value cannot be less than zero.".into()),
        }
        return Ok(());
    }
    let links: Vec<_> = design.links_at(id).map(|link| link.id).collect();
    let index = design.joint_index(id);
    let hinge = index.and_then(|index| Hinge::of(design, index));
    let start = design.positions();
    let joint = design.joint_mut(id).ok_or("The item does not exist.")?;
    match row {
        X => joint.at[0] = parse(text)?,
        Y => joint.at[1] = parse(text)?,
        GROUND => {
            joint.ground = match (text, joint.ground) {
                ("0", _) => Ground::Free,
                ("1", _) => Ground::Fixed,
                ("2", Ground::Slider { angle }) => Ground::Slider { angle },
                ("2", _) => Ground::Slider { angle: 0. },
                _ => return Err("There is no such choice.".into()),
            };
            design.drop_loose();
        }
        SLIDER_ANGLE => {
            joint.ground = Ground::Slider {
                angle: parse(text)?,
            }
        }
        MOTOR_SPEED => {
            let speed = parse(text)?;
            joint.motor.as_mut().ok_or("The joint has no motor.")?.speed = speed;
        }
        MOTOR_LINK => {
            let index: usize = text.parse().map_err(|_| "There is no such choice.")?;
            let link = *links.get(index).ok_or("There is no such choice.")?;
            joint.motor.as_mut().ok_or("The joint has no motor.")?.link = link;
        }
        LIMITED if text == "1" => {
            let hinge = hinge.ok_or("The joint has no angle to limit.")?;
            let angle = hinge.angle(&start).round();
            joint.limits = Some([angle - FIRST_LIMIT, angle + FIRST_LIMIT]);
        }
        LIMITED => joint.limits = None,
        LOWEST | HIGHEST => {
            let angle = parse(text)?;
            let [lowest, highest] = joint.limits.ok_or("The joint has no limits.")?;
            let limits = if row == LOWEST {
                [angle, highest]
            } else {
                [lowest, angle]
            };
            if !are_limits(limits) {
                return Err(
                    "The lowest angle has to be below the highest one, by less than a whole turn."
                        .into(),
                );
            }
            joint.limits = Some(limits);
        }
        MOST_ACCELERATION | MOST_TORQUE => {
            let is_endless = text.trim().is_empty() || text.trim().eq_ignore_ascii_case(NO_LIMIT);
            let most = if is_endless {
                None
            } else {
                Some(above_zero(parse(text)?, "limit")?)
            };
            let motion = joint.motion.get_or_insert_default();
            if row == MOST_ACCELERATION {
                motion.most_acceleration = most;
            } else {
                motion.most_torque = most;
            }
        }
        PIN_DIAMETER => joint.pin_diameter = Some(above_zero(parse(text)?, "diameter")?),
        FRICTION | SLIDER_FRICTION | COEFFICIENT | DRAG | SLIDER_DRAG => {
            let friction = parse(text)?;
            if friction < 0. {
                return Err("The friction cannot be less than zero.".into());
            }
            match row {
                FRICTION => joint.friction = friction,
                SLIDER_FRICTION => joint.slider_friction = friction,
                COEFFICIENT => joint.coefficient = friction,
                DRAG => joint.drag = friction,
                _ => joint.slider_drag = friction,
            }
        }
        TRACE => joint.is_traced = text == "1",
        _ => return Err("The joint has no such value.".into()),
    }
    Ok(())
}
