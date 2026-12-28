//! What is controlled: something that turns an input into an output.

use serde::{Deserialize, Serialize};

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
}

const KINDS: [(PlantKind, &str); 6] = [
    (PlantKind::FirstOrder, "First Order (Motor Speed, Heater)"),
    (PlantKind::SecondOrder, "Second Order"),
    (PlantKind::Mass, "Mass with Spring and Damper"),
    (PlantKind::MotorPosition, "Motor Position"),
    (PlantKind::Pendulum, "Upright Pendulum"),
    (PlantKind::TransferFunction, "Transfer Function"),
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
        if matches!(kind, FirstOrder | SecondOrder | MotorPosition) {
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
        if self.kind != PlantKind::TransferFunction {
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
        let below = order(&self.denominator).ok_or("The denominator is zero.")?;
        let above = order(&self.numerator).ok_or("The numerator is zero.")?;
        if above >= below {
            return Err(
                "The denominator needs a higher power of s than the numerator. Otherwise the plant answers at once, which nothing real does."
                    .into(),
            );
        }
        if below > 8 {
            return Err("The plant can have at most the eighth power of s.".into());
        }
        Ok(())
    }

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
        }
    }
}

fn polynomial_text(values: &[f64]) -> String {
    let last = values.len() - 1;
    let terms = values.iter().enumerate().filter(|(_, value)| **value != 0.);
    let mut text = String::new();
    for (index, value) in terms {
        let power = match last - index {
            0 => "",
            1 => "s",
            2 => "s²",
            3 => "s³",
            4 => "s⁴",
            5 => "s⁵",
            6 => "s⁶",
            7 => "s⁷",
            _ => "s⁸",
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
        format!(
            "({}) / ({}){delay}",
            polynomial_text(&self.numerator),
            polynomial_text(&self.denominator)
        )
    }

    /// What a wave of this frequency becomes, in rad/s.
    pub fn at(&self, frequency: f64) -> Complex {
        let s = complex(0., frequency);
        polynomial(&self.numerator, s) / polynomial(&self.denominator, s)
            * Complex::turn(-frequency * self.delay)
    }

    pub fn poles(&self) -> Vec<Complex> {
        roots(&self.denominator)
    }

    /// Whether it runs away by itself.
    pub fn falls_over(&self) -> bool {
        self.poles().iter().any(|pole| pole.re > 1e-9)
    }

    /// Whether a larger input makes the output larger, or smaller.
    pub fn sign(&self) -> f64 {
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
        let poles = self.poles();
        let largest = poles.iter().fold(0_f64, |most, pole| most.max(pole.abs()));
        let sizes = poles.iter().map(|pole| pole.abs());
        let slowest = sizes
            .filter(|size| *size > largest * 1e-6 && *size > 1e-9)
            .fold(f64::INFINITY, f64::min);
        if slowest.is_finite() { slowest } else { 1. }
    }

    /// The plant for steps of a time. The input stays the same in each step.
    pub fn sampled(&self, time: f64) -> Sampled {
        let order = self.denominator.len() - 1;
        let first = self.denominator[0];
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
