//! What is controlled: something that turns an input into an output.

use serde::{Deserialize, Serialize};

use super::{
    formula,
    linear::{Root, all, expanded, read_roots, roots_text},
};
use crate::{
    Result,
    fields::{Field, Kind},
    numbers::{Complex, Matrix, complex, polynomial, roots, solve},
};

/// Gravity, in m/s².
const GRAVITY: f64 = 9.81;
const POSITIVE: [f64; 2] = [1e-6, 1e6];
const ANY: [f64; 2] = [-1e6, 1e6];

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlantKind {
    FirstOrder,
    SecondOrder,
    Mass,
    MotorPosition,
    Pendulum,
    TransferFunction,
    Formula,
    PolesAndZeros,
}

const KINDS: [(PlantKind, &str); 8] = [
    (PlantKind::FirstOrder, "First Order (Motor Speed, Heater)"),
    (PlantKind::SecondOrder, "Second Order"),
    (PlantKind::Mass, "Mass with Spring and Damper"),
    (PlantKind::MotorPosition, "Motor Position"),
    (PlantKind::Pendulum, "Upright Pendulum"),
    (PlantKind::Formula, "Formula in s or z"),
    (PlantKind::PolesAndZeros, "Poles and Zeros"),
    (PlantKind::TransferFunction, "Numerator and Denominator"),
];

/// The values of all kinds are kept, so that a person can go back to one.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Plant {
    pub kind: PlantKind,
    pub gain: f64,
    /// In seconds.
    pub time_constant: f64,
    /// In rad/s.
    pub frequency: f64,
    pub damping_ratio: f64,
    /// In kg.
    pub mass: f64,
    /// In N·s/m.
    pub damping: f64,
    /// In N/m.
    pub stiffness: f64,
    /// In m.
    pub length: f64,
    pub numerator: Vec<f64>,
    pub denominator: Vec<f64>,
    pub formula: String,
    pub zeros: Vec<Root>,
    pub poles: Vec<Root>,
    /// In seconds.
    pub delay: f64,
}

impl Default for Plant {
    fn default() -> Self {
        Self {
            kind: PlantKind::Mass,
            gain: 1.,
            time_constant: 1.,
            frequency: 2.,
            damping_ratio: 0.3,
            mass: 1.,
            damping: 1.,
            stiffness: 5.,
            length: 0.5,
            numerator: vec![1.],
            denominator: vec![1., 1.],
            formula: "10/(s*(s+2))".into(),
            zeros: Vec::new(),
            poles: vec![Root::real(-1.), Root::real(-4.)],
            delay: 0.,
        }
    }
}

/// A transfer function with the highest powers first, and a delay.
#[derive(Clone, Debug)]
pub struct Transfer {
    pub numerator: Vec<f64>,
    pub denominator: Vec<f64>,
    pub delay: f64,
    /// The time of its steps, if the plant is given in z instead of in s.
    pub sample: Option<f64>,
}

/// The plant between two moments, with an input that stays the same.
#[derive(Clone, Debug)]
pub struct Sampled {
    pub time: f64,
    pub a: Matrix,
    pub b: Vec<f64>,
    pub c: Vec<f64>,
    pub delay: f64,
}

impl Plant {
    pub fn fields(&mut self, section: usize) -> Vec<Field<'_>> {
        let kind = self.kind;
        let chosen = KINDS.iter().position(|(other, _)| *other == kind);
        let mut fields = vec![Field {
            section,
            row: 0,
            name: "Plant",
            kind: Kind::Choice {
                names: KINDS.iter().map(|(_, name)| *name).collect(),
                chosen: chosen.unwrap_or_default(),
                choose: Box::new(|index| self.kind = KINDS[index].0),
            },
        }];
        let mut number = |row, name, value, unit, allowed| {
            let kind = Kind::Number {
                value,
                unit,
                allowed,
            };
            fields.push(Field {
                section,
                row,
                name,
                kind,
            });
        };
        use PlantKind::*;
        if matches!(
            kind,
            FirstOrder | SecondOrder | MotorPosition | PolesAndZeros
        ) {
            number(1, "Gain", &mut self.gain, "", ANY);
        }
        if matches!(kind, FirstOrder | MotorPosition) {
            number(2, "Time Constant", &mut self.time_constant, "s", POSITIVE);
        }
        if kind == SecondOrder {
            number(
                3,
                "Natural Frequency",
                &mut self.frequency,
                "rad/s",
                POSITIVE,
            );
            number(4, "Damping Ratio", &mut self.damping_ratio, "", [0., 100.]);
        }
        if matches!(kind, Mass | Pendulum) {
            number(5, "Mass", &mut self.mass, "kg", POSITIVE);
            let (unit, name) = if kind == Mass {
                ("N·s/m", "Damping")
            } else {
                ("N·m·s", "Friction")
            };
            number(6, name, &mut self.damping, unit, [0., 1e6]);
        }
        if kind == Mass {
            number(7, "Stiffness", &mut self.stiffness, "N/m", [0., 1e6]);
        }
        if kind == Pendulum {
            number(8, "Length", &mut self.length, "m", POSITIVE);
        }
        number(11, "Delay", &mut self.delay, "s", [0., 1e4]);
        if kind == Formula {
            let formula = &mut self.formula;
            let typed = Kind::Typed {
                text: formula.clone(),
                set: Box::new(|text| {
                    formula::read(text)?;
                    *formula = text.trim().into();
                    Ok(())
                }),
            };
            fields.insert(
                1,
                Field {
                    section,
                    row: 12,
                    name: "Formula",
                    kind: typed,
                },
            );
        } else if kind == PolesAndZeros {
            let place = fields.len() - 1;
            fields.insert(place, roots_field(section, 13, "Zeros", &mut self.zeros));
            fields.insert(
                place + 1,
                roots_field(section, 14, "Poles", &mut self.poles),
            );
        }
        if kind == TransferFunction {
            let coefficients = |row, name, values| Field {
                section,
                row,
                name,
                kind: Kind::Numbers(values),
            };
            let place = fields.len() - 1;
            fields.insert(place, coefficients(9, "Numerator", &mut self.numerator));
            fields.insert(
                place + 1,
                coefficients(10, "Denominator", &mut self.denominator),
            );
        }
        fields
    }

    pub fn check(&self) -> Result<()> {
        use PlantKind::*;
        if !matches!(self.kind, TransferFunction | Formula | PolesAndZeros) {
            return if self.gain == 0. {
                Err("A plant with a gain of zero cannot be controlled.".into())
            } else {
                Ok(())
            };
        }
        let order = |values: &[f64]| {
            let first = values.iter().position(|value| *value != 0.)?;
            Some(values.len() - 1 - first)
        };
        if self.kind == Formula {
            formula::read(&self.formula)?;
        }
        let Transfer {
            numerator,
            denominator,
            ..
        } = self.transfer();
        let below = order(&denominator).ok_or("The denominator is zero.")?;
        let above = order(&numerator).ok_or("The numerator is zero.")?;
        if above >= below {
            return Err(
                "The plant needs a higher power below the line than above, or more poles than zeros. Otherwise it answers at once, which nothing real does."
                    .into(),
            );
        }
        if below > 8 {
            return Err("The plant can have at most the eighth power.".into());
        }
        Ok(())
    }

    /// Whether it is given for steps of time, in z.
    pub fn is_sampled(&self) -> bool {
        self.kind == PlantKind::Formula
            && formula::read(&self.formula).is_ok_and(|formula| formula.is_sampled)
    }

    /// The plant as it is given. A plant in z does not know the time of its
    /// steps yet.
    pub fn transfer(&self) -> Transfer {
        let (gain, time) = (self.gain, self.time_constant);
        let (mass, damping, stiffness) = (self.mass, self.damping, self.stiffness);
        let (numerator, denominator) = match self.kind {
            PlantKind::FirstOrder => (vec![gain], vec![time, 1.]),
            PlantKind::SecondOrder => {
                let square = self.frequency * self.frequency;
                let middle = 2. * self.damping_ratio * self.frequency;
                (vec![gain * square], vec![1., middle, square])
            }
            PlantKind::Mass => (vec![1.], vec![mass, damping, stiffness]),
            PlantKind::MotorPosition => (vec![gain], vec![time, 1., 0.]),
            PlantKind::Pendulum => {
                let inertia = mass * self.length * self.length;
                let falling = mass * GRAVITY * self.length;
                (vec![1.], vec![inertia, damping, -falling])
            }
            PlantKind::Formula => match formula::read(&self.formula) {
                Ok(formula) => (formula.value.numerator, formula.value.denominator),
                // The check of the design has refused it before.
                Err(_) => (vec![0.], vec![1.]),
            },
            PlantKind::PolesAndZeros => {
                let above = expanded(&all(&self.zeros));
                let above = above.iter().map(|value| value * gain).collect();
                (above, expanded(&all(&self.poles)))
            }
            PlantKind::TransferFunction => {
                let trimmed = |values: &[f64]| {
                    let zeros = values.iter().take_while(|value| **value == 0.).count();
                    values[zeros..].to_vec()
                };
                (trimmed(&self.numerator), trimmed(&self.denominator))
            }
        };
        Transfer {
            numerator,
            denominator,
            delay: self.delay,
            sample: None,
        }
    }
}

pub fn roots_field<'a>(
    section: usize,
    row: usize,
    name: &'static str,
    roots: &'a mut Vec<Root>,
) -> Field<'a> {
    let kind = Kind::Typed {
        text: roots_text(roots),
        set: Box::new(|text| {
            *roots = read_roots(text)?;
            Ok(())
        }),
    };
    Field {
        section,
        row,
        name,
        kind,
    }
}

pub fn polynomial_text(values: &[f64], variable: char) -> String {
    let last = values.len() - 1;
    let terms = values.iter().enumerate().filter(|(_, value)| **value != 0.);
    let mut text = String::new();
    for (index, value) in terms {
        let power: String = match last - index {
            0 => String::new(),
            1 => variable.into(),
            power => {
                let digits = power.to_string();
                let raised = digits.bytes().filter_map(|digit| {
                    let place = usize::from(digit - b'0');
                    ['⁰', '¹', '²', '³', '⁴', '⁵', '⁶', '⁷', '⁸', '⁹'].get(place)
                });
                std::iter::once(&variable).chain(raised).collect()
            }
        };
        let sign = match (text.is_empty(), *value < 0.) {
            (true, false) => "",
            (true, true) => "−",
            (false, false) => " + ",
            (false, true) => " − ",
        };
        let size = value.abs();
        let number = if size == 1. && !power.is_empty() {
            String::new()
        } else {
            crate::fields::rounded(size)
        };
        text += &format!("{sign}{number}{power}");
    }
    text
}

impl Transfer {
    pub fn text(&self) -> String {
        let delay = if self.delay > 0. {
            format!(", {} later", crate::fields::with_unit(self.delay, "s"))
        } else {
            String::new()
        };
        let variable = if self.sample.is_some() { 'z' } else { 's' };
        format!(
            "({}) / ({}){delay}",
            polynomial_text(&self.numerator, variable),
            polynomial_text(&self.denominator, variable)
        )
    }

    /// What a wave of this frequency becomes, in rad/s.
    pub fn at(&self, frequency: f64) -> Complex {
        let s = match self.sample {
            Some(sample) => Complex::turn(frequency * sample),
            None => complex(0., frequency),
        };
        polynomial(&self.numerator, s) / polynomial(&self.denominator, s)
            * Complex::turn(-frequency * self.delay)
    }

    pub fn poles(&self) -> Vec<Complex> {
        roots(&self.denominator)
    }

    /// The poles as they would be in s, which tell how fast the plant is.
    pub fn speeds(&self) -> Vec<Complex> {
        let poles = self.poles();
        let Some(sample) = self.sample else {
            return poles;
        };
        // A pole at zero is only a delay.
        let lasting = poles.iter().filter(|pole| pole.abs() > 1e-9);
        lasting
            .map(|pole| pole.ln() * (1. / sample).into())
            .collect()
    }

    /// The plant with another gain, and faster or slower by a factor.
    pub fn varied(&self, gain: f64, speed: f64) -> Self {
        let changed = |values: &[f64], factor: f64| {
            let last = values.len() - 1;
            let powers = values.iter().enumerate();
            powers
                .map(|(index, value)| {
                    let power = if self.sample.is_some() {
                        0
                    } else {
                        last - index
                    };
                    factor * value / speed.powi(power as i32)
                })
                .collect()
        };
        Self {
            numerator: changed(&self.numerator, gain),
            denominator: changed(&self.denominator, 1.),
            delay: self.delay / speed,
            sample: self.sample,
        }
    }

    /// Whether it runs away by itself.
    pub fn falls_over(&self) -> bool {
        self.speeds().iter().any(|pole| pole.re > 1e-9)
    }

    /// Whether a larger input makes the output larger, or smaller.
    pub fn sign(&self) -> f64 {
        if let Some(sample) = self.sample {
            let steady = self.at(1e-6 / sample).re;
            if steady.is_finite() && !self.falls_over() {
                return steady.signum();
            }
        }
        let lasting = |values: &[f64]| values.iter().rev().find(|value| **value != 0.).copied();
        let sizes = match self.numerator.last() {
            Some(last) if *last != 0. && !self.falls_over() => {
                (Some(*last), lasting(&self.denominator))
            }
            _ => (
                self.numerator.first().copied(),
                self.denominator.first().copied(),
            ),
        };
        (sizes.0.unwrap_or(1.) * sizes.1.unwrap_or(1.)).signum()
    }

    /// The slowest speed at which the plant itself changes, in rad/s.
    pub fn slowest(&self) -> f64 {
        let poles = self.speeds();
        let largest = poles.iter().fold(0_f64, |most, pole| most.max(pole.abs()));
        let sizes = poles.iter().map(|pole| pole.abs());
        let slowest = sizes
            .filter(|size| *size > largest * 1e-6 && *size > 1e-9)
            .fold(f64::INFINITY, f64::min);
        match self.sample {
            _ if slowest.is_finite() => slowest,
            Some(sample) => 0.1 / sample,
            None => 1.,
        }
    }

    /// The plant for steps of a time. The input stays the same in each step.
    pub fn sampled(&self, time: f64) -> Sampled {
        let order = self.denominator.len() - 1;
        let first = self.denominator[0];
        if self.sample.is_some() {
            let mut a = Matrix::zero(order, order);
            for row in 0..order - 1 {
                *a.at(row, row + 1) = 1.;
            }
            for column in 0..order {
                *a.at(order - 1, column) = -self.denominator[order - column] / first;
            }
            let mut b = vec![0.; order];
            b[order - 1] = 1.;
            let mut c = vec![0.; order];
            for (power, value) in self.numerator.iter().rev().enumerate() {
                c[power] = value / first;
            }
            return Sampled {
                time,
                a,
                b,
                c,
                delay: self.delay,
            };
        }
        // The states are the output of the denominator and its derivatives,
        // each measured in a unit of time that suits the plant. Without that,
        // fast plants have numbers of very different sizes.
        let scale = self
            .poles()
            .iter()
            .fold(1e-3_f64, |most, pole| most.max(pole.abs()));
        let mut joined = Matrix::zero(order + 1, order + 1);
        for row in 0..order - 1 {
            *joined.at(row, row + 1) = scale * time;
        }
        for column in 0..order {
            let coefficient = self.denominator[order - column] / first;
            let size = scale.powi(order as i32 - 1 - column as i32);
            *joined.at(order - 1, column) = -coefficient / size * time;
        }
        *joined.at(order - 1, order) = time;
        let step = joined.exponential();
        let mut a = Matrix::zero(order, order);
        for row in 0..order {
            for column in 0..order {
                *a.at(row, column) = step.get(row, column);
            }
        }
        let mut c = vec![0.; order];
        for (power, value) in self.numerator.iter().rev().enumerate() {
            c[power] = value / first / scale.powi(order as i32 - 1 - power as i32);
        }
        Sampled {
            time,
            a,
            b: (0..order).map(|row| step.get(row, order)).collect(),
            c,
            delay: self.delay,
        }
    }
}

impl Sampled {
    /// What a wave becomes that is only looked at once in each step.
    pub fn at(&self, frequency: f64) -> Option<Complex> {
        let z = Complex::turn(frequency * self.time);
        let order = self.b.len();
        let rows = (0..order).map(|row| {
            let mut line: Vec<_> = (0..order)
                .map(|column| Complex::from(-self.a.get(row, column)))
                .collect();
            line[row] = line[row] + z;
            line.push(self.b[row].into());
            line
        });
        let states = solve(rows.collect(), Complex::abs)?;
        let output = states
            .iter()
            .zip(&self.c)
            .fold(Complex::default(), |sum, (state, c)| {
                sum + *state * (*c).into()
            });
        Some(output * Complex::turn(-frequency * self.delay))
    }

    pub fn step(&self, state: &mut Vec<f64>, input: f64) {
        let mut next = self.a.times_vector(state);
        for (value, b) in next.iter_mut().zip(&self.b) {
            *value += b * input;
        }
        *state = next;
    }
}
