//! The values of an item that a person can change, as numbered rows.

use serde::Serialize;

use crate::{
    design::{Design, Ground, Result, are_limits},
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
    joint.or_else(link).or_else(spring)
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
        let space = if unit == "°" { "" } else { " " };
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
        }
        return Ok(());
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
        TRACE => joint.is_traced = text == "1",
        _ => return Err("The joint has no such value.".into()),
    }
    Ok(())
}
