//! The shape of a section: the family of four digits by NACA.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::fields::{Field, Kind};

/// In percent of the chord.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Aerofoil {
    pub camber: f64,
    pub camber_position: f64,
    pub thickness: f64,
}

impl Default for Aerofoil {
    fn default() -> Self {
        Self {
            camber: 2.,
            camber_position: 40.,
            thickness: 12.,
        }
    }
}

impl Aerofoil {
    #[cfg(test)]
    pub fn naca(camber: f64, camber_position: f64, thickness: f64) -> Self {
        Self {
            camber,
            camber_position,
            thickness,
        }
    }

    pub fn fields(&mut self, section: usize) -> Vec<Field<'_>> {
        let Self {
            camber,
            camber_position,
            thickness,
        } = self;
        let number = |row, name, value, allowed| Field {
            section,
            row,
            name,
            kind: Kind::Number {
                value,
                unit: "%",
                allowed,
            },
        };
        vec![
            number(1, "Camber", camber, [0., 9.5]),
            number(2, "Position of Camber", camber_position, [10., 90.]),
            number(3, "Thickness", thickness, [4., 40.]),
        ]
    }

    pub fn name(&self) -> String {
        let digits = [self.camber, self.camber_position / 10., self.thickness];
        if digits.iter().all(|digit| digit.fract().abs() < 1e-9) {
            let position = if self.camber == 0. { 0. } else { digits[1] };
            format!("NACA {}{position}{:02}", digits[0], digits[2])
        } else {
            "Between the common NACA shapes".into()
        }
    }

    fn half_thickness(&self, x: f64, edge: f64) -> f64 {
        let shape = 0.2969 * x.sqrt() - 0.1260 * x - 0.3516 * x * x + 0.2843 * x.powi(3)
            - 0.1036 * x.powi(4);
        5. * self.thickness / 100. * shape + edge / 2. * x
    }

    /// The height and the slope of the middle line.
    fn middle(&self, x: f64) -> (f64, f64) {
        let (height, place) = (self.camber / 100., self.camber_position / 100.);
        if height == 0. {
            return (0., 0.);
        }
        let square = if x < place {
            place * place
        } else {
            (1. - place) * (1. - place)
        };
        let start = if x < place { 0. } else { 1. - 2. * place };
        (
            height / square * (start + 2. * place * x - x * x),
            2. * height / square * (place - x),
        )
    }

    /// Points from the trailing edge over the lower side and the nose to the
    /// upper side, for a chord of one. The edge is the thickness at the end.
    pub fn outline(&self, pieces: usize, edge: f64) -> Vec<[f64; 2]> {
        let half = pieces / 2;
        let point = |index: usize, side: f64| {
            let x = (1. + (PI * index as f64 / half as f64).cos()) / 2.;
            let thickness = self.half_thickness(x, edge);
            let (height, slope) = self.middle(x);
            let angle = slope.atan();
            [
                x - side * thickness * angle.sin(),
                height + side * thickness * angle.cos(),
            ]
        };
        let lower = (0..=half).map(|index| point(index, -1.));
        let upper = (0..half).rev().map(|index| point(index, 1.));
        lower.chain(upper).collect()
    }
}
