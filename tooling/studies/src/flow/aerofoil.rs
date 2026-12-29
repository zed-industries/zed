//! The shape of a section: the family of four digits by NACA, or any other
//! that a person imports.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::{
    Result,
    fields::{Field, Kind},
};

/// In percent of the chord.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Aerofoil {
    pub camber: f64,
    pub camber_position: f64,
    pub thickness: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imported: Option<Imported>,
    /// Whether the imported shape is used. It stays when a person tries
    /// another.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_imported: bool,
}

/// A shape from a file, with its nose at zero and its end at one.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Imported {
    pub name: String,
    /// From the nose to the end.
    upper: Vec<[f64; 2]>,
    lower: Vec<[f64; 2]>,
}

impl Default for Aerofoil {
    fn default() -> Self {
        Self {
            camber: 2.,
            camber_position: 40.,
            thickness: 12.,
            imported: None,
            is_imported: false,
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
            ..Self::default()
        }
    }

    pub fn fields(&mut self, section: usize) -> Vec<Field<'_>> {
        let Self {
            camber,
            camber_position,
            thickness,
            imported,
            is_imported,
        } = self;
        let is_used = *is_imported;
        let mut fields = Vec::new();
        if let Some(imported) = imported {
            fields.push(Field {
                section,
                row: 0,
                name: "Shape",
                kind: Kind::Choice {
                    names: vec!["NACA, Four Digits", &imported.name],
                    chosen: usize::from(is_used),
                    choose: Box::new(|index| *is_imported = index == 1),
                },
            });
            if is_used {
                return fields;
            }
        }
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
        fields.extend([
            number(1, "Camber", camber, [0., 9.5]),
            number(2, "Position of Camber", camber_position, [10., 90.]),
            number(3, "Thickness", thickness, [4., 40.]),
        ]);
        fields
    }

    pub fn check(&self) -> Result<()> {
        match &self.imported {
            Some(imported) => imported.check(),
            None if self.is_imported => Err("The imported aerofoil is missing.".into()),
            None => Ok(()),
        }
    }

    pub fn import(&mut self, name: &str, text: &str) -> Result<()> {
        self.imported = Some(Imported::read(name, text)?);
        self.is_imported = true;
        Ok(())
    }

    fn used(&self) -> Option<&Imported> {
        self.imported.as_ref().filter(|_| self.is_imported)
    }

    /// The most thickness and the most camber, in percent.
    pub fn readings(&self) -> Vec<String> {
        let mut readings = vec![self.name()];
        if let Some(imported) = self.used() {
            let (mut thickness, mut camber) = ((0_f64, 0.), (0_f64, 0.));
            for index in 1..200 {
                let x = f64::from(index) / 200.;
                let (upper, lower) = (height(&imported.upper, x), height(&imported.lower, x));
                if upper - lower > thickness.0 {
                    thickness = (upper - lower, x);
                }
                let middle = (upper + lower) / 2.;
                if middle.abs() > camber.0.abs() {
                    camber = (middle, x);
                }
            }
            for (name, (size, x)) in [("Thickness", thickness), ("Camber", camber)] {
                readings.push(format!(
                    "{name} = {:.1}% at {:.0}% of the chord",
                    size * 100.,
                    x * 100.
                ));
            }
        }
        readings
    }

    pub fn name(&self) -> String {
        if let Some(imported) = self.used() {
            return imported.name.clone();
        }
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
        if let Some(Imported { upper, lower, .. }) = self.used() {
            let point = |index: usize, side: &[[f64; 2]], edge: f64| {
                let x = (1. + (PI * index as f64 / half as f64).cos()) / 2.;
                [x, height(side, x) + edge / 2. * x]
            };
            let lower = (0..=half).map(|index| point(index, lower, -edge));
            let upper = (0..half).rev().map(|index| point(index, upper, edge));
            return lower.chain(upper).collect();
        }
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

/// How far around the nose a place on the chord is. A round nose is steep, but
/// over this angle it is a smooth curve.
fn turn(x: f64) -> f64 {
    (1. - 2. * x.clamp(0., 1.)).acos()
}

/// The height of a side at a place on the chord: a curve through its points
/// that does not swing over between them (Fritsch and Carlson).
fn height(side: &[[f64; 2]], x: f64) -> f64 {
    let at = turn(x);
    let after = side.partition_point(|point| turn(point[0]) < at);
    let index = after.clamp(1, side.len() - 1) - 1;
    let secant = |index: usize| {
        let ([x, y], [to_x, to_y]) = (side[index], side[index + 1]);
        (to_y - y) / (turn(to_x) - turn(x))
    };
    let slope = |index: usize| {
        if index == 0 {
            return secant(0);
        }
        if index + 1 == side.len() {
            return secant(index - 1);
        }
        let (before, after) = (secant(index - 1), secant(index));
        if before * after <= 0. {
            0.
        } else {
            2. * before * after / (before + after)
        }
    };
    let ([from, y], [to, to_y]) = (side[index], side[index + 1]);
    let (from, to) = (turn(from), turn(to));
    let width = to - from;
    let share = ((at - from) / width).clamp(0., 1.);
    let (square, cube) = (share * share, share * share * share);
    y * (2. * cube - 3. * square + 1.)
        + slope(index) * width * (cube - 2. * square + share)
        + to_y * (3. * square - 2. * cube)
        + slope(index + 1) * width * (cube - square)
}

impl Imported {
    fn check(&self) -> Result<()> {
        for side in [&self.upper, &self.lower] {
            let is_whole = side.len() >= 5
                && side.len() <= 1_000
                && side.first() == Some(&[0., 0.])
                && side.last() == Some(&[1., 0.]);
            let is_forward = side.windows(2).all(|pair| pair[0][0] < pair[1][0]);
            let is_near = side.iter().all(|point| point[1].abs() < 0.5);
            if !is_whole || !is_forward || !is_near {
                return Err("The aerofoil has no shape that Zee can use.".into());
            }
        }
        let is_open = (1..40).all(|index| {
            let x = f64::from(index) / 40.;
            height(&self.upper, x) > height(&self.lower, x)
        });
        if is_open {
            Ok(())
        } else {
            Err("The upper and the lower side of the aerofoil cross.".into())
        }
    }

    /// Reads the usual files with coordinates: once around from the end over
    /// the upper side (Selig), or one side after the other from the nose
    /// (Lednicer).
    pub fn read(name: &str, text: &str) -> Result<Self> {
        let mut title = None;
        let mut points: Vec<[f64; 2]> = Vec::new();
        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let words = line.split(|letter: char| letter.is_whitespace() || ",;".contains(letter));
            let numbers: std::result::Result<Vec<f64>, _> = words
                .filter(|word| !word.is_empty())
                .map(str::parse)
                .collect();
            match numbers {
                Ok(numbers) if numbers.len() >= 2 && numbers.iter().all(|it| it.is_finite()) => {
                    points.push([numbers[0], numbers[1]]);
                }
                _ if points.is_empty() && title.is_none() => title = Some(line.to_owned()),
                _ if points.is_empty() => {}
                _ => return Err(format!("“{line}” is not a point of an aerofoil.")),
            }
        }
        let around = match points.first() {
            // The numbers of points on both sides.
            Some([upper, lower]) if *upper > 2. && *lower > 2. => {
                let count = *upper as usize;
                if points.len() != 1 + count + *lower as usize {
                    return Err("The file does not have as many points as it says.".into());
                }
                let mut around: Vec<_> = points[1..=count].iter().rev().copied().collect();
                around.extend(&points[count + 1..]);
                around
            }
            _ => points,
        };
        if around.len() < 10 || around.len() > 2_000 {
            return Err("The file needs between 10 and 2000 points.".into());
        }
        let ends = [around[0], around[around.len() - 1]];
        let end = [0, 1].map(|axis| (ends[0][axis] + ends[1][axis]) / 2.);
        let far = |point: &[f64; 2]| (point[0] - end[0]).hypot(point[1] - end[1]);
        let nose = (0..around.len())
            .max_by(|one, other| far(&around[*one]).total_cmp(&far(&around[*other])))
            .unwrap_or_default();
        let chord = far(&around[nose]);
        let start = around[nose];
        if chord.is_nan() || chord <= 0. {
            return Err("The aerofoil has no chord.".into());
        }
        let (cosine, sine) = ((end[0] - start[0]) / chord, (end[1] - start[1]) / chord);
        let placed = |point: &[f64; 2]| {
            let (x, y) = ((point[0] - start[0]) / chord, (point[1] - start[1]) / chord);
            [x * cosine + y * sine, y * cosine - x * sine]
        };
        let side = |points: &mut dyn Iterator<Item = &[f64; 2]>| {
            let mut side: Vec<[f64; 2]> = vec![[0., 0.]];
            let placed: Vec<_> = points.map(placed).collect();
            // The end is drawn sharp here. Its thickness is chosen later.
            let edge = placed.last().map_or(0., |point| point[1]);
            for [x, y] in placed {
                let is_after = side.last().is_some_and(|last| x > last[0] + 1e-5);
                if is_after && x < 1. - 1e-5 {
                    // Longer numbers may change when a file is read again.
                    side.push([x, y - edge * x].map(|value| (value * 1e6).round() / 1e6));
                }
            }
            side.push([1., 0.]);
            side
        };
        let one = side(&mut around[..=nose].iter().rev());
        let other = side(&mut around[nose..].iter());
        let (upper, lower) = if height(&one, 0.3) >= height(&other, 0.3) {
            (one, other)
        } else {
            (other, one)
        };
        let title = title.filter(|title| title.len() <= 60);
        let read = Self {
            name: title.unwrap_or_else(|| name.to_owned()),
            upper,
            lower,
        };
        read.check()?;
        Ok(read)
    }
}

/// The upper and the lower side as heights, to find out what is inside.
pub struct Sides {
    /// The highest and the lowest place for each step along the chord.
    heights: Vec<[f64; 2]>,
}

impl Sides {
    const STEPS: usize = 128;

    pub fn new(outline: &[[f64; 2]]) -> Self {
        let next = outline.iter().cycle().skip(1);
        let edges: Vec<_> = outline.iter().zip(next).collect();
        let heights = (0..=Self::STEPS).map(|step| {
            // The ends themselves can lie between two edges.
            let x = (step as f64 / Self::STEPS as f64).clamp(1e-4, 1. - 1e-4);
            let crossed = edges.iter().filter_map(|(from, to)| {
                let share = (x - from[0]) / (to[0] - from[0]);
                (0. ..=1.)
                    .contains(&share)
                    .then(|| from[1] + (to[1] - from[1]) * share)
            });
            crossed.fold([f64::NEG_INFINITY, f64::INFINITY], |[high, low], y| {
                [high.max(y), low.min(y)]
            })
        });
        Self {
            heights: heights.collect(),
        }
    }

    /// Whether a point is inside. All is in chords. Where the aerofoil is
    /// thinner than `least`, it counts as that thick.
    pub fn holds(&self, [x, y]: [f64; 2], least: f64) -> bool {
        if !(0. ..=1.).contains(&x) {
            return false;
        }
        let step = x * Self::STEPS as f64;
        let index = (step as usize).min(Self::STEPS - 1);
        let part = step - index as f64;
        let [one, other] = [self.heights[index], self.heights[index + 1]];
        let [high, low] = [0, 1].map(|side| one[side] + (other[side] - one[side]) * part);
        let extra = ((least - (high - low)) / 2.).max(0.);
        low - extra <= y && y <= high + extra
    }
}
