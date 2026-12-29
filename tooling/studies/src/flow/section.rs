//! The flow around a section of endless length.
//!
//! Vortices on the surface give the pressure without friction (Kuethe and
//! Chow). Thin layers of slow fluid follow from it: laminar by Thwaites, then
//! turbulent by Head. Small waves in the laminar layer grow until it becomes
//! turbulent (the e^N method, as in Drela's XFOIL). The layers give the drag,
//! and the place where the flow leaves the surface, which takes away lift
//! (Kirchhoff).

use std::f64::consts::{PI, TAU};

use super::aerofoil::Aerofoil;
use crate::numbers::solve;

const PIECES: usize = 120;
/// The layers grow without end at the very end of the surface, where the flow
/// without friction stops.
const END: f64 = 0.97;
/// The flow stays on the surface if it only leaves it behind this place.
const NEARLY_END: f64 = 0.93;
/// The shape of a turbulent layer that lets go of the surface.
const LETS_GO: f64 = 2.4;

/// What leaves the surface also changes the pressure in front of it, so lift is
/// lost faster than the layers alone tell. Fits measurements by NACA.
const LOSS: f64 = 1.75;

/// What the flow brings to a section with a chord of one.
#[derive(Clone, Copy, Debug)]
pub struct Stream {
    pub reynolds: f64,
    /// How much the speed of the free flow varies, as a share of it.
    pub turbulence: f64,
    /// The height of the grains on the surface.
    pub grains: f64,
}

impl Stream {
    /// A quiet flow over a smooth surface.
    #[cfg(test)]
    pub fn calm(reynolds: f64) -> Self {
        Self {
            reynolds,
            turbulence: 0.0007,
            grains: 0.,
        }
    }

    /// How often the waves in the layer can grow by a factor of e before it
    /// becomes turbulent (Mack).
    fn growth(&self) -> f64 {
        (-8.43 - 2.4 * self.turbulence.max(1e-5).ln()).clamp(0., 14.)
    }
}

/// The flow without friction, for any angle.
#[derive(Clone, Debug)]
pub struct Section {
    /// The middles of the pieces.
    middles: Vec<[f64; 2]>,
    lengths: Vec<f64>,
    /// The speed along each piece when the flow comes from the front, and when
    /// it comes from below.
    speeds: [Vec<f64>; 2],
}

/// What the section does at one angle, for a chord of one.
#[derive(Clone, Copy, Debug, Default)]
pub struct Coefficients {
    pub lift: f64,
    pub drag: f64,
    /// Around the quarter of the chord. Positive lifts the nose.
    pub moment: f64,
    /// Where the flow leaves the upper side, as a share of the chord.
    pub separation: f64,
    /// Where the layers on the upper and the lower side become turbulent.
    pub transition: [f64; 2],
    /// The lowest pressure coefficient.
    pub suction: f64,
}

/// One side of the section, from the nose to the end.
struct Side {
    /// The way along the surface, the speed, and the place on the chord.
    points: Vec<[f64; 3]>,
}

struct Layer {
    drag: f64,
    separation: f64,
    transition: f64,
}

impl Section {
    pub fn new(aerofoil: &Aerofoil) -> Self {
        let corners = aerofoil.outline(PIECES, 0.);
        let count = corners.len() - 1;
        let middle = |index: usize| {
            let ([x, y], [to_x, to_y]) = (corners[index], corners[index + 1]);
            [(x + to_x) / 2., (y + to_y) / 2.]
        };
        let middles: Vec<_> = (0..count).map(middle).collect();
        let sides = |index: usize| {
            let ([x, y], [to_x, to_y]) = (corners[index], corners[index + 1]);
            [to_x - x, to_y - y]
        };
        let lengths: Vec<_> = (0..count)
            .map(|index| sides(index)[0].hypot(sides(index)[1]))
            .collect();
        let angles: Vec<_> = (0..count)
            .map(|index| sides(index)[1].atan2(sides(index)[0]))
            .collect();
        // The strength changes along each piece from corner to corner. Two
        // factors for each pair of pieces tell what it does across and along.
        let mut across = vec![vec![0.; count + 1]; count + 1];
        let mut along = vec![vec![0.; count + 1]; count];
        for row in 0..count {
            for column in 0..count {
                let ([cn1, cn2], [ct1, ct2]) = if row == column {
                    ([-1., 1.], [PI / 2., PI / 2.])
                } else {
                    let [x, y] = [
                        middles[row][0] - corners[column][0],
                        middles[row][1] - corners[column][1],
                    ];
                    let (sine, cosine) = angles[column].sin_cos();
                    let length = lengths[column];
                    let a = -x * cosine - y * sine;
                    let b = x * x + y * y;
                    let (c, d) = (angles[row] - angles[column]).sin_cos();
                    let e = x * sine - y * cosine;
                    let f = (1. + length * (length + 2. * a) / b).ln();
                    let g = (e * length).atan2(b + a * length);
                    let turned = angles[row] - 2. * angles[column];
                    let p = x * turned.sin() + y * turned.cos();
                    let q = x * turned.cos() - y * turned.sin();
                    let cn2 = d + 0.5 * q * f / length - (a * c + d * e) * g / length;
                    let cn1 = 0.5 * d * f + c * g - cn2;
                    let ct2 = c + 0.5 * p * f / length + (a * d - c * e) * g / length;
                    let ct1 = 0.5 * c * f - d * g - ct2;
                    ([cn1, cn2], [ct1, ct2])
                };
                across[row][column] += cn1;
                across[row][column + 1] += cn2;
                along[row][column] += ct1;
                along[row][column + 1] += ct2;
            }
        }
        // The flow leaves the end smoothly on both sides (Kutta).
        across[count][0] = 1.;
        across[count][count] = 1.;
        let speeds = [0., PI / 2.].map(|flow| {
            let rows = across.iter().enumerate().map(|(row, factors)| {
                let mut row_of = factors.clone();
                row_of.push(angles.get(row).map_or(0., |angle| (angle - flow).sin()));
                row_of
            });
            let strengths = solve(rows.collect(), f64::abs).unwrap_or(vec![0.; count + 1]);
            let speed = |row: usize| {
                let vortices = crate::numbers::dot(&along[row], &strengths);
                (angles[row] - flow).cos() + vortices
            };
            (0..count).map(speed).collect()
        });
        Self {
            middles,
            lengths,
            speeds,
        }
    }

    /// The speed along the surface, in the order of the outline.
    fn speeds(&self, angle: f64) -> Vec<f64> {
        let (sine, cosine) = angle.to_radians().sin_cos();
        let [front, below] = &self.speeds;
        let pairs = front.iter().zip(below);
        pairs
            .map(|(front, below)| front * cosine + below * sine)
            .collect()
    }

    /// The pressure coefficient along the chord: the lower and the upper side.
    pub fn pressures(&self, angle: f64) -> [Vec<[f64; 2]>; 2] {
        let speeds = self.speeds(angle);
        let points: Vec<_> = self
            .middles
            .iter()
            .zip(&speeds)
            .map(|([x, _], speed)| [*x, 1. - speed * speed])
            .collect();
        let half = points.len() / 2;
        let lower = points[..half].iter().rev().copied().collect();
        [lower, points[half..].to_vec()]
    }

    /// Lift and moment without friction.
    fn ideal(&self, speeds: &[f64], angle: f64) -> (f64, f64, f64) {
        let (mut lift, mut moment, mut suction) = (0., 0., 0_f64);
        let count = self.middles.len();
        let (sine, cosine) = angle.to_radians().sin_cos();
        for index in 0..count {
            let pressure = 1. - speeds[index] * speeds[index];
            suction = suction.min(pressure);
            let [x, y] = self.middles[index];
            let next = self.middles[(index + 1) % count];
            let before = self.middles[(index + count - 1) % count];
            let away = [next[0] - before[0], next[1] - before[1]];
            let size = away[0].hypot(away[1]);
            // The outline goes around clockwise, so its left side is outside.
            let push = -pressure * self.lengths[index];
            let force = [-away[1] / size * push, away[0] / size * push];
            lift += force[1] * cosine - force[0] * sine;
            moment += -(x - 0.25) * force[1] + y * force[0];
        }
        (lift, moment, suction)
    }

    pub fn at(&self, angle: f64, stream: &Stream) -> Coefficients {
        let speeds = self.speeds(angle);
        let (lift, moment, suction) = self.ideal(&speeds, angle);
        // The upper side goes on from where the flow divides.
        let half = speeds.len() / 2;
        let changes = |index: &usize| speeds[*index] <= 0. && speeds[index + 1] > 0.;
        let nose = (0..speeds.len() - 1)
            .filter(changes)
            .min_by_key(|index| index.abs_diff(half))
            .unwrap_or(half);
        let side = |indices: &mut dyn Iterator<Item = usize>| {
            let mut way = 0.;
            let mut points = Vec::new();
            for index in indices {
                way += self.lengths[index] / 2.;
                points.push([way, speeds[index].abs(), self.middles[index][0]]);
                way += self.lengths[index] / 2.;
            }
            Side { points }
        };
        let upper = side(&mut (nose + 1..speeds.len())).layer(stream);
        let lower = side(&mut (0..=nose).rev()).layer(stream);
        let leaving = if lift >= 0. { &upper } else { &lower };
        let stays = (1. - LOSS * (1. - leaving.separation)).max(0.);
        let kept = ((1. + stays.sqrt()) / 2.).powi(2);
        // The layers bend the flow at the end a little, which costs lift even
        // where nothing separates. This share fits measurements.
        let friction = 1. - 0.5 * stream.reynolds.max(1e4).powf(-0.12);
        // The angle from where there is no lift, as a thin section has it.
        let from_zero = (lift / TAU).atan();
        let wake = (lift * kept * from_zero.tan()).abs() * (1. - stays.sqrt()).powi(2);
        Coefficients {
            lift: lift * friction * kept,
            drag: upper.drag + lower.drag + wake,
            moment: moment * friction * kept - 0.12 * lift * (1. - kept),
            separation: upper.separation,
            transition: [upper.transition, lower.transition],
            suction,
        }
    }
}

/// Shape factor and shear of a laminar layer, by Thwaites' parameter.
fn laminar(parameter: f64) -> f64 {
    let parameter = parameter.clamp(-0.09, 0.1);
    if parameter >= 0. {
        2.61 - 3.75 * parameter + 5.24 * parameter * parameter
    } else {
        2.088 + 0.0731 / (0.14 + parameter)
    }
}

/// Head's shape of the outer part of a turbulent layer, and back.
fn outer_shape(shape: f64) -> f64 {
    if shape <= 1.6 {
        3.3 + 0.8234 * (shape - 1.1).max(1e-3).powf(-1.287)
    } else {
        3.3 + 1.5501 * (shape - 0.6778).powf(-3.064)
    }
}

fn shape_of(outer: f64) -> f64 {
    if outer <= 3.32 {
        3.
    } else if outer < 5.3 {
        0.6778 + 1.1536 * (outer - 3.3).powf(-0.326)
    } else {
        1.1 + 0.86 * (outer - 3.3).powf(-0.777)
    }
}

/// How fast small waves grow along a laminar layer with a thickness (Drela and
/// Giles). Nothing grows in a layer that is thin enough.
fn waves(shape: f64, of_thickness: f64, thickness: f64) -> f64 {
    let shape = shape.max(2.05);
    let own = 1. / (shape - 1.);
    let start = (1.415 * own - 0.489) * (20. * own - 12.9).tanh() + 3.295 * own + 0.44;
    let steep = 2.4 * shape - 3.7 + 2.5 * (1.5 * shape - 4.65).tanh();
    let by_thickness = 0.01 * (steep * steep + 0.25).sqrt();
    let length = (6.54 * shape - 14.07) / (shape * shape);
    let change = 0.058 * (shape - 4.).powi(2) * own - 0.068;
    let rate = by_thickness * (change + length) / 2.;
    if of_thickness > 10_f64.powf(start) {
        (rate / thickness).max(0.)
    } else {
        0.
    }
}

/// Grains that reach this far into the layer make it turbulent at once
/// (Braslow).
const TRIPS: f64 = 600.;

impl Side {
    fn layer(&self, stream: &Stream) -> Layer {
        let Stream {
            reynolds, grains, ..
        } = *stream;
        let most_growth = stream.growth();
        let points = &self.points;
        let mut integral = 0.;
        let mut thickness = 0_f64;
        let mut shape = 2.6;
        let mut outer = 0.;
        let mut is_turbulent = false;
        let mut separation = 1.;
        let mut transition = 1.;
        let mut grown = 0.;
        let mut last_speed = 1e-3;
        for index in 0..points.len() {
            let [way, speed, place] = points[index];
            let speed = speed.max(1e-3);
            let before = index
                .checked_sub(1)
                .map_or([0., 0., 0.], |index| points[index]);
            let step = way - before[0];
            let slope = (speed - before[1]) / step;
            if place > END && index > points.len() / 2 {
                break;
            }
            if !is_turbulent {
                integral += (speed.powi(5) + before[1].powi(5)) / 2. * step;
                thickness = (0.45 / reynolds * integral / speed.powi(6)).sqrt();
                let parameter = thickness * thickness * reynolds * slope;
                shape = laminar(parameter);
                let of_thickness = reynolds * speed * thickness;
                grown += waves(shape, of_thickness, thickness) * step;
                // The speed at the top of the grains, in a layer whose speed
                // rises evenly from the surface.
                let shear = (parameter.max(-0.09) + 0.09).powf(0.62);
                let reached = (shear * grains / thickness.max(1e-12)).min(1.);
                let is_tripped = reynolds * speed * reached * grains > TRIPS;
                let is_ready = grown >= most_growth && of_thickness > 40.;
                if (is_ready || is_tripped || parameter < -0.09) && index > 1 {
                    transition = place;
                    is_turbulent = true;
                    shape = 1.4;
                    outer = outer_shape(shape);
                }
            } else {
                // Small steps, because the shape changes fast before it lets go.
                const PARTS: usize = 8;
                let part = step / PARTS as f64;
                // A plate whose grains stand out of its layer (Schlichting).
                let rough = if grains > 0. {
                    let ratio = (way / grains).max(10.);
                    (2.87 + 1.58 * ratio.log10()).powf(-2.5)
                } else {
                    0.
                };
                for index in 0..PARTS {
                    let speed = before[1] + slope * part * (index as f64 + 0.5);
                    let of_thickness = (reynolds * speed * thickness).max(10.);
                    let smooth = 0.246 * 10_f64.powf(-0.678 * shape) * of_thickness.powf(-0.268);
                    let shear = smooth.max(rough);
                    let growth = shear / 2. - (shape + 2.) * thickness / speed * slope;
                    // More friction also mixes more of the free flow into the
                    // layer. Otherwise it would let go far too soon.
                    let mixing = (shear / smooth).powf(0.25);
                    let taken = 0.0306 * (outer - 3.).max(0.01).powf(-0.6169) * mixing;
                    let change = (taken - outer * (growth + thickness / speed * slope)) / thickness;
                    thickness = (thickness + growth * part).max(1e-9);
                    outer = (outer + change * part).clamp(3.2, 20.);
                    shape = shape_of(outer);
                }
                if shape > LETS_GO {
                    if place < NEARLY_END {
                        separation = place;
                    }
                    last_speed = speed;
                    break;
                }
            }
            last_speed = speed;
        }
        // Squire and Young: how much the slow fluid spreads behind the end.
        let shape = shape.min(LETS_GO);
        Layer {
            drag: 2. * thickness * last_speed.powf((shape + 5.) / 2.),
            separation,
            transition,
        }
    }
}

/// The coefficients at many angles, to look up those in between.
#[derive(Clone, Debug)]
pub struct Polar {
    values: Vec<Coefficients>,
}

const LOWEST: f64 = -20.;
const HIGHEST: f64 = 30.;

impl Polar {
    pub fn new(section: &Section, stream: &Stream) -> Self {
        let count = (HIGHEST - LOWEST) as usize;
        let angles = (0..=count).map(|index| LOWEST + index as f64);
        Self {
            values: angles.map(|angle| section.at(angle, stream)).collect(),
        }
    }

    pub fn at(&self, angle: f64) -> Coefficients {
        let place =
            (angle.clamp(LOWEST, HIGHEST) - LOWEST).min((self.values.len() - 1) as f64 - 1e-9);
        let index = place as usize;
        let share = place - index as f64;
        let (one, other) = (self.values[index], self.values[index + 1]);
        let between = |one: f64, other: f64| one + (other - one) * share;
        Coefficients {
            lift: between(one.lift, other.lift),
            drag: between(one.drag, other.drag),
            moment: between(one.moment, other.moment),
            separation: between(one.separation, other.separation),
            transition: [0, 1].map(|side| between(one.transition[side], other.transition[side])),
            suction: between(one.suction, other.suction),
        }
    }

    /// The angle without lift, in degrees.
    pub fn zero(&self) -> f64 {
        let pairs = self.values.windows(2).enumerate();
        pairs
            .filter(|(_, pair)| pair[0].lift <= 0. && pair[1].lift > 0.)
            .map(|(index, pair)| {
                LOWEST + index as f64 - pair[0].lift / (pair[1].lift - pair[0].lift)
            })
            .min_by(|a, b| a.abs().total_cmp(&b.abs()))
            .unwrap_or(0.)
    }

    /// The angle and the size of the most lift.
    pub fn most(&self) -> (f64, f64) {
        let zero = self.zero();
        let after = self.values.iter().enumerate();
        let mut best = (zero, 0.);
        for (index, value) in after {
            let angle = LOWEST + index as f64;
            if angle < zero {
                continue;
            }
            if value.lift < best.1 - 0.02 {
                break;
            }
            if value.lift > best.1 {
                best = (angle, value.lift);
            }
        }
        best
    }
}
