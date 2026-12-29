//! How a motor with limits speeds up and slows down on its way between them.
//!
//! A person draws the speed over the time of one way. It is zero at both ends,
//! and smooth in between, so that the motor never needs an endless force.

use serde::{Deserialize, Serialize};

use crate::design::Result;

/// The time and the speed of a point, as shares of the whole.
pub type CurvePoint = [f64; 2];

/// Points that are closer than this could not be told apart or grabbed.
const LEAST_APART: f64 = 0.02;
/// A motor has to get somewhere.
const LEAST_PEAK: f64 = 0.1;
const MOST_POINTS: usize = 16;
/// Where the slope of each piece is looked at to find the steepest place.
const PIECES: usize = 32;

/// What a person says about the motion of a motor with limits.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Motion {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub curve: Vec<CurvePoint>,
    /// In degrees per second, for each second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub most_acceleration: Option<f64>,
    /// What the motor can do, in N·mm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub most_torque: Option<f64>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    /// At full speed for as long as possible.
    Brisk,
    Smooth,
    GentleStart,
    GentleStop,
}

impl Preset {
    pub fn points(self) -> Vec<CurvePoint> {
        match self {
            Self::Brisk => vec![[0., 0.], [0.1, 1.], [0.9, 1.], [1., 0.]],
            Self::Smooth => vec![[0., 0.], [0.25, 0.7], [0.5, 1.], [0.75, 0.7], [1., 0.]],
            Self::GentleStart => vec![[0., 0.], [0.3, 0.25], [0.7, 1.], [0.88, 0.9], [1., 0.]],
            Self::GentleStop => vec![[0., 0.], [0.12, 0.9], [0.3, 1.], [0.7, 0.25], [1., 0.]],
        }
    }
}

/// What the graph of a cam can start from.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiftPreset {
    /// As the angles of the cam say.
    Angles,
    Even,
    Twice,
    SlowRise,
    SlowFall,
}

impl LiftPreset {
    /// Shares of the turn and of the lift. None are left to the angles.
    pub fn points(self) -> Vec<CurvePoint> {
        match self {
            Self::Angles => Vec::new(),
            Self::Even => vec![[0., 0.], [0.5, 1.], [1., 0.]],
            Self::Twice => vec![[0., 0.], [0.25, 1.], [0.5, 0.], [0.75, 1.], [1., 0.]],
            Self::SlowRise => vec![[0., 0.], [0.7, 1.], [1., 0.]],
            Self::SlowFall => vec![[0., 0.], [0.3, 1.], [1., 0.]],
        }
    }
}

impl Motion {
    pub fn points(&self) -> Vec<CurvePoint> {
        if self.curve.is_empty() {
            Preset::Brisk.points()
        } else {
            self.curve.clone()
        }
    }

    pub fn check(&self) -> Result<()> {
        let is_missing_or_positive =
            |number: Option<f64>| number.is_none_or(|number| number.is_finite() && number > 0.);
        if !is_missing_or_positive(self.most_acceleration)
            || !is_missing_or_positive(self.most_torque)
        {
            return Err("The most that a motor can do has to be more than zero.".into());
        }
        if self.curve.is_empty() {
            return Ok(());
        }
        check_points(&self.curve)
    }
}

/// Checks a curve that starts and ends at zero.
pub fn check_points(points: &[CurvePoint]) -> Result<()> {
    let (Some([first, start]), Some([last, end])) = (points.first(), points.last()) else {
        return Err("The curve has no points.".into());
    };
    if [*first, *start, *last, *end] != [0., 0., 1., 0.] {
        return Err("The curve has to start and end at zero.".into());
    }
    if points.len() > MOST_POINTS {
        return Err(format!("A curve can have at most {MOST_POINTS} points."));
    }
    let is_apart = |pair: &[CurvePoint]| pair[1][0] - pair[0][0] >= LEAST_APART - 1e-9;
    if !points.windows(2).all(is_apart) {
        return Err("Two points of the curve are too close.".into());
    }
    if !points.iter().all(|[_, speed]| (0. ..=1.).contains(speed)) {
        return Err("The curve has to stay between nothing and the most.".into());
    }
    if points.iter().all(|[_, speed]| *speed < LEAST_PEAK) {
        return Err("Hardly anything would move with this curve.".into());
    }
    Ok(())
}

/// A smooth line through the points that never leaves the room between two of
/// them (Fritsch and Carlson).
#[derive(Clone, Debug)]
pub struct Curve {
    points: Vec<CurvePoint>,
    slopes: Vec<f64>,
    /// The way that is done at each point.
    ways: Vec<f64>,
}

impl Curve {
    pub fn new(points: Vec<CurvePoint>) -> Self {
        let rises: Vec<_> = points
            .windows(2)
            .map(|pair| (pair[1][1] - pair[0][1]) / (pair[1][0] - pair[0][0]))
            .collect();
        let slope = |index: usize| {
            let before = index.checked_sub(1).and_then(|index| rises.get(index));
            match (before, rises.get(index)) {
                (Some(before), Some(after)) if before * after > 0. => {
                    // The harmonic mean keeps the line between the points.
                    2. * before * after / (before + after)
                }
                (Some(_), Some(_)) => 0.,
                (Some(only), None) | (None, Some(only)) => *only,
                (None, None) => 0.,
            }
        };
        let slopes: Vec<_> = (0..points.len()).map(slope).collect();
        let mut ways = vec![0.];
        for index in 1..points.len() {
            let width = points[index][0] - points[index - 1][0];
            let [from, to] = [points[index - 1][1], points[index][1]];
            let bend = width * (slopes[index - 1] - slopes[index]) / 12.;
            ways.push(ways[index - 1] + width * ((from + to) / 2. + bend));
        }
        Self {
            points,
            slopes,
            ways,
        }
    }

    fn piece(&self, time: f64) -> (usize, f64, f64) {
        let after = self.points.partition_point(|[at, _]| *at <= time);
        let index = after.clamp(1, self.points.len() - 1) - 1;
        let width = self.points[index + 1][0] - self.points[index][0];
        (
            index,
            width,
            ((time - self.points[index][0]) / width).clamp(0., 1.),
        )
    }

    pub fn speed(&self, time: f64) -> f64 {
        let (index, width, t) = self.piece(time);
        let [from, to] = [self.points[index][1], self.points[index + 1][1]];
        let [start, end] = [self.slopes[index] * width, self.slopes[index + 1] * width];
        let (square, cube) = (t * t, t * t * t);
        from * (2. * cube - 3. * square + 1.)
            + start * (cube - 2. * square + t)
            + to * (3. * square - 2. * cube)
            + end * (cube - square)
    }

    pub fn acceleration(&self, time: f64) -> f64 {
        let (index, width, t) = self.piece(time);
        let [from, to] = [self.points[index][1], self.points[index + 1][1]];
        let [start, end] = [self.slopes[index], self.slopes[index + 1]];
        let square = t * t;
        (to - from) * (6. * t - 6. * square) / width
            + start * (3. * square - 4. * t + 1.)
            + end * (3. * square - 2. * t)
    }

    fn way_done(&self, time: f64) -> f64 {
        let (index, width, t) = self.piece(time);
        let [from, to] = [self.points[index][1], self.points[index + 1][1]];
        let [start, end] = [self.slopes[index] * width, self.slopes[index + 1] * width];
        let (square, cube, fourth) = (t * t, t * t * t, t * t * t * t);
        let done = from * (fourth / 2. - cube + t)
            + start * (fourth / 4. - 2. * cube / 3. + square / 2.)
            + to * (cube - fourth / 2.)
            + end * (fourth / 4. - cube / 3.);
        self.ways[index] + width * done
    }

    /// The speed in the middle of the whole time.
    pub fn mean(&self) -> f64 {
        self.ways.last().copied().unwrap_or_default()
    }

    /// The share of the whole way at a time.
    pub fn progress(&self, time: f64) -> f64 {
        self.way_done(time) / self.mean()
    }

    /// The time at a share of the whole way.
    fn time_at(&self, progress: f64) -> f64 {
        let (mut early, mut late) = (0., 1.);
        for _ in 0..60 {
            let middle = (early + late) / 2.;
            if self.progress(middle) < progress {
                early = middle;
            } else {
                late = middle;
            }
        }
        (early + late) / 2.
    }

    fn steepest(&self) -> f64 {
        let widths = self.points.windows(2);
        let times = widths.flat_map(|pair| {
            let [from, to] = [pair[0][0], pair[1][0]];
            // A hair inside, because each end belongs to two pieces.
            (0..=PIECES).map(move |piece| {
                let share = (piece as f64 / PIECES as f64).clamp(1e-9, 1. - 1e-9);
                from + (to - from) * share
            })
        });
        times.fold(0., |most, time| most.max(self.acceleration(time).abs()))
    }
}

/// How a motor goes there and back between two angles, in radians.
#[derive(Clone, Debug)]
pub struct Sweep {
    lowest: f64,
    span: f64,
    curve: Curve,
    /// The speed where the curve is at its full height. Always positive.
    pub speed: f64,
    /// The time from one limit to the other.
    pub duration: f64,
    /// The time since it was at the lowest angle.
    time: f64,
}

impl Sweep {
    /// Goes on from an angle between the limits, in the direction of the speed.
    pub fn new(
        [lowest, highest]: [f64; 2],
        angle: f64,
        speed: f64,
        motion: &Motion,
    ) -> Option<Self> {
        if speed == 0. {
            return None;
        }
        let span = highest - lowest;
        let curve = Curve::new(motion.points());
        // With more time for the same way, all speeds shrink alike, and the
        // acceleration shrinks with their square.
        let allowed = motion.most_acceleration.map_or(f64::INFINITY, |most| {
            (most.to_radians() * span / (curve.mean() * curve.steepest())).sqrt()
        });
        let speed_shown = speed.abs().min(allowed);
        let duration = span / (speed_shown * curve.mean());
        let passed = ((angle - lowest) / span).clamp(0., 1.);
        let time = if speed > 0. {
            curve.time_at(passed) * duration
        } else {
            (1. + curve.time_at(1. - passed)) * duration
        };
        Some(Self {
            lowest,
            span,
            curve,
            speed: speed_shown,
            duration,
            time,
        })
    }

    pub fn advance(&mut self, time: f64) {
        self.time = (self.time + time).rem_euclid(2. * self.duration);
    }

    /// The angle and the speed.
    pub fn state(&self) -> (f64, f64) {
        let is_back = self.time > self.duration;
        let time = self.time / self.duration - if is_back { 1. } else { 0. };
        let (passed, speed) = (
            self.curve.progress(time),
            self.speed * self.curve.speed(time),
        );
        if is_back {
            (self.lowest + self.span * (1. - passed), -speed)
        } else {
            (self.lowest + self.span * passed, speed)
        }
    }

    /// The share of the time there and back that has passed.
    pub fn share(&self) -> f64 {
        self.time / (2. * self.duration)
    }

    /// The largest acceleration, in radians per second, for each second.
    pub fn most_acceleration(&self) -> f64 {
        self.speed * self.curve.steepest() / self.duration
    }

    pub fn curve(&self) -> &Curve {
        &self.curve
    }
}
