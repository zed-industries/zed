//! Finds good values for a controller.

use serde::Deserialize;

use super::{
    Design, Kind, Limits,
    plant::Transfer,
    response::{Pace, is_stable, runner, simulate, unwrapped, waves},
};
use crate::Result;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    Calm,
    Balanced,
    Fast,
}

impl Style {
    /// How much a disturbance may grow at the worst frequency, and how much
    /// faster than the plant the loop may be.
    fn allowed(self) -> (f64, f64) {
        match self {
            Self::Calm => (1.35, 1.5),
            Self::Balanced => (1.6, 4.),
            Self::Fast => (2., 12.),
        }
    }
}

/// The phase margin that the search aims for, in degrees.
const MARGIN: f64 = 60.;
const CANDIDATES: usize = 36;
/// The time that is compared, in times of the slowest part of the plant.
const COMPARED: f64 = 15.;
/// The derivative is filtered at this share of its own time.
const FILTER_SHARE: f64 = 0.1;
/// Over how many times the time of the derivative the integral acts. A long
/// one overshoots less, a short one removes a disturbance sooner.
const INTEGRAL_SHARES: [f64; 3] = [4., 10., 30.];
const OVERSHOOT_WEIGHT: f64 = 10.;

pub fn tune(design: &mut Design, style: Style) -> Result<()> {
    let found = match design.controller.kind {
        Kind::Pid => pid(design, style)?,
        Kind::Mpc => mpc(design, style)?,
        Kind::Compensator => {
            return Err(
                "Tune finds the values of a PID or of a prediction. For poles and zeros, use Optimise Controller."
                    .into(),
            );
        }
    };
    design.controller = found.controller;
    // A time that was typed for the old values rarely fits the new ones.
    design.test.duration = None;
    Ok(())
}

/// The error over time. Errors that last count more, and so does overshoot.
fn error_of(design: &Design, duration: f64) -> Option<f64> {
    let pace = Pace::of(design, duration);
    let sampled = design.transfer().sampled(pace.step);
    let sample = pace.step * pace.steps_per_sample as f64;
    let mut runner = runner(design, design.limits, sample).ok()?;
    let mut tested = design.clone();
    if tested.test.reference == 0. {
        tested.test.reference = 1.;
    }
    let reference = tested.test.reference;
    let trace = simulate(&tested, &sampled, &mut runner, pace, reference * 0.5, 0.);
    if trace.outputs.last()?.abs() > 1e6 * reference.abs() {
        return None;
    }
    let half = trace.outputs.len() / 2;
    let errors = trace.outputs.iter().enumerate();
    let sum: f64 = errors
        .map(|(index, output)| {
            let since = (index % half.max(1)) as f64 * pace.step;
            since * (output - reference).abs() / reference.abs()
        })
        .sum();
    let beyond = trace.outputs[..half]
        .iter()
        .map(|output| output / reference - 1.);
    let overshoot = beyond.fold(0., f64::max);
    let weighted = sum * pace.step * (1. + OVERSHOOT_WEIGHT * overshoot);
    weighted.is_finite().then_some(weighted)
}

/// The time in which candidates are compared.
pub fn compared(plant: &Transfer) -> f64 {
    COMPARED / plant.slowest()
}

fn pid(design: &Design, style: Style) -> Result<Design> {
    let plant = design.transfer();
    let slowest = plant.slowest();
    let (most_sensitive, mut most_speed) = style.allowed();
    if plant.falls_over() {
        // The loop has to be faster than the fall.
        most_speed *= 3.;
    }
    let duration = compared(&plant);
    let speeds: Vec<_> = (0..CANDIDATES)
        .map(|index| {
            let share = index as f64 / (CANDIDATES - 1) as f64;
            slowest * 0.1 * (most_speed * 10.).powf(share)
        })
        .collect();
    let sign = plant.sign();
    let turned = |speed: &f64| (plant.at(*speed) * sign.into()).angle().to_degrees();
    let phases = unwrapped(speeds.iter().map(turned));
    let mut found: Vec<(f64, f64, Design)> = Vec::new();
    let ways = speeds.iter().zip(phases);
    let ways = ways.flat_map(|way| INTEGRAL_SHARES.map(|share| (way, share)));
    for ((speed, phase), share) in ways {
        // What the controller has to add at the frequency where the loop has
        // a gain of one.
        let missing = MARGIN - 180. - phase;
        let is_lead = missing >= -15.;
        if !(-80. ..=72.).contains(&missing) || (!is_lead && share != INTEGRAL_SHARES[0]) {
            continue;
        }
        let mut candidate = design.clone();
        let controller = &mut candidate.controller;
        let slope = missing.to_radians().tan();
        controller.proportional = missing.to_radians().cos() / plant.at(*speed).abs();
        if is_lead {
            let time = (slope + (slope * slope + 4. / share).sqrt()) / 2. / speed;
            controller.integral = controller.proportional / (share * time);
            controller.derivative = controller.proportional * time;
            controller.filter = time * FILTER_SHARE;
        } else {
            controller.integral = -controller.proportional * slope * speed;
            controller.derivative = 0.;
        }
        controller.proportional *= sign;
        controller.integral *= sign;
        controller.derivative *= sign;
        if !is_stable(&candidate, duration)? {
            continue;
        }
        let sensitivity = waves(&candidate, &plant).sensitivity;
        if let Some(error) = error_of(&candidate, duration) {
            found.push((sensitivity, error, candidate));
        }
    }
    let calm = found
        .iter()
        .filter(|(sensitivity, ..)| *sensitivity <= most_sensitive);
    let least = calm
        .clone()
        .map(|(_, error, _)| *error)
        .fold(f64::INFINITY, f64::min);
    // The first is the slowest, which needs the least of the actuator.
    let best = calm.clone().find(|(_, error, _)| *error <= least * 1.02);
    let best = best.or_else(|| found.iter().min_by(|a, b| a.0.total_cmp(&b.0)));
    best.map(|(.., design)| design.clone()).ok_or_else(|| {
        "No values were found that keep this plant stable. A shorter sample time or a shorter delay can help."
            .into()
    })
}

fn mpc(design: &Design, style: Style) -> Result<Design> {
    let plant = design.transfer();
    let slowest = plant.slowest();
    let (_, most_speed) = style.allowed();
    let mut start = design.clone();
    let controller = &mut start.controller;
    let duration = compared(&plant);
    if !design.plant.is_sampled() {
        controller.sample_time = crate::fields::parse(&crate::fields::rounded(0.15 / slowest))?;
    }
    let delay = (plant.delay / controller.sample_time).round() as usize;
    controller.moves = 5;
    controller.horizon = (delay + 25).min(120);
    start.limits = design.limits;
    let weakest = 0.03 / most_speed;
    let mut best: Option<(f64, Design)> = None;
    for step in 0..10 {
        let mut candidate = start.clone();
        candidate.controller.smoothness = weakest * 2_f64.powi(step);
        if !is_stable(&candidate, duration)? {
            continue;
        }
        if let Some(error) = error_of(&candidate, duration)
            && best.as_ref().is_none_or(|(least, _)| error < least * 0.98)
        {
            best = Some((error, candidate));
        }
    }
    best.map(|(_, design)| design)
        .ok_or_else(|| "No values were found that keep this plant stable.".into())
}

impl Design {
    /// Without a typed time, long enough to see the loop settle twice.
    pub fn shown_duration(&self) -> f64 {
        if let Some(duration) = self.test.duration {
            return duration;
        }
        let plant = self.transfer();
        let slowest = plant.slowest();
        let of_plant = 16. / slowest;
        let delay = plant.delay * 12.;
        match self.controller.kind {
            Kind::Pid | Kind::Compensator => {
                let crossover = waves(self, &plant).crossover;
                let shown = crossover.map_or(of_plant, |crossover| 40. / crossover);
                shown.min(of_plant * 4.) + delay
            }
            Kind::Mpc => {
                let ahead = self.controller.horizon as f64 * self.controller.sample_time;
                (4. * ahead).min(of_plant * 4.) + delay
            }
        }
    }

    /// A filter needs some doubt about the sensor, even about a perfect one.
    pub fn assumed_noise(&self) -> f64 {
        let step = self.test.reference.abs();
        self.test
            .noise
            .max(if step > 0. { step * 0.01 } else { 0.01 })
    }

    pub fn has_limits(&self) -> bool {
        self.limits != Limits::default()
    }
}
