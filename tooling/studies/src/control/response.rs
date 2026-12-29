//! How the plant and its controller behave together, over time and for waves.

use std::f64::consts::{PI, TAU};

use super::{
    Design, Kind, Limits,
    linear::Stepper,
    mpc::{Model, Mpc},
    pid::{self, Pid, Steps},
    plant::{Sampled, Transfer},
};
use crate::{
    Result,
    numbers::{Complex, complex, dot},
};

/// Steps in the shown time of a controller that never stops to calculate.
const CONTINUOUS_STEPS: f64 = 4_000.;
const LEAST_STEPS: f64 = 1_500.;
const MOST_STEPS: f64 = 200_000.;
const WAVES: usize = 1_200;

pub enum Runner {
    Pid(Pid),
    Mpc(Mpc),
    Compensator(Stepper),
}

impl Runner {
    pub fn step(&mut self, reference: f64, measured: f64) -> f64 {
        match self {
            Self::Pid(pid) => pid.step(reference, measured),
            Self::Mpc(mpc) => mpc.step(reference, measured),
            Self::Compensator(stepper) => stepper.step(reference, measured),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Trace {
    pub times: Vec<f64>,
    /// What the plant really does, without the noise of the sensor.
    pub outputs: Vec<f64>,
    pub inputs: Vec<f64>,
    /// The moments at which the controller calculates, with what it reads.
    #[cfg_attr(not(test), allow(dead_code))]
    pub samples: Vec<[f64; 2]>,
}

/// How the time is cut for a simulation.
#[derive(Clone, Copy, Debug)]
pub struct Pace {
    pub duration: f64,
    pub step: f64,
    /// The steps between two calculations of the controller.
    pub steps_per_sample: usize,
}

impl Pace {
    pub fn of(design: &Design, duration: f64) -> Self {
        if !design.is_discrete() {
            return Self {
                duration,
                step: duration / CONTINUOUS_STEPS,
                steps_per_sample: 1,
            };
        }
        let sample = design.controller.sample_time;
        let duration = duration.max(20. * sample).min(MOST_STEPS * sample);
        let steps_per_sample = if design.plant.is_sampled() {
            // A plant in z does not tell what happens between its steps.
            1.
        } else {
            (sample / (duration / LEAST_STEPS)).ceil().max(1.)
        };
        Self {
            duration,
            step: sample / steps_per_sample,
            steps_per_sample: steps_per_sample as usize,
        }
    }
}

/// Numbers that look random, but are the same each time.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> f64 {
        let mut share = || {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1_u64 << 53) as f64
        };
        let (one, other) = (share().max(1e-300), share());
        (-2. * one.ln()).sqrt() * (TAU * other).cos()
    }
}

pub fn runner(design: &Design, limits: Limits, sample: f64) -> Result<Runner> {
    Ok(match design.controller.kind {
        Kind::Pid => Runner::Pid(Pid::new(Steps::of(&design.controller, limits, sample))),
        Kind::Mpc => Runner::Mpc(Mpc::new(Model::new(
            &design.transfer(),
            &design.controller,
            limits,
            design.assumed_noise(),
        )?)),
        Kind::Compensator => {
            Runner::Compensator(Stepper::new(design.compensator()?, limits, sample))
        }
    })
}

/// What the loop is told and what pushes it, over time.
pub struct Events<'a> {
    pub wanted: &'a dyn Fn(f64) -> f64,
    pub push: &'a dyn Fn(f64) -> f64,
    pub noise: f64,
}

/// Follows the wanted value from the start, with the disturbance from the
/// middle of the time on.
pub fn simulate(
    design: &Design,
    sampled: &Sampled,
    runner: &mut Runner,
    pace: Pace,
    disturbance: f64,
    noise: f64,
) -> Trace {
    let half = (pace.duration / pace.step).round() * pace.step / 2.;
    let events = Events {
        wanted: &|_| design.test.reference,
        // The times are sums of steps, which are not exact.
        push: &|time| {
            if time >= half * (1. - 1e-9) {
                disturbance
            } else {
                0.
            }
        },
        noise,
    };
    follow(sampled, runner, pace, &events)
}

pub fn follow(sampled: &Sampled, runner: &mut Runner, pace: Pace, events: &Events) -> Trace {
    let count = (pace.duration / pace.step).round() as usize;
    let delay = (sampled.delay / pace.step).round() as usize;
    let mut state = vec![0.; sampled.b.len()];
    let mut trace = Trace::default();
    let mut random = Noise(0x9e37_79b9_7f4a_7c15);
    let mut input = 0.;
    for step in 0..=count {
        let output = dot(&sampled.c, &state);
        if step % pace.steps_per_sample == 0 {
            let error = if events.noise > 0. {
                events.noise * random.next()
            } else {
                0.
            };
            let measured = output + error;
            input = runner.step((events.wanted)(step as f64 * pace.step), measured);
            trace.samples.push([measured, input]);
        }
        trace.times.push(step as f64 * pace.step);
        trace.outputs.push(output);
        trace.inputs.push(input);
        if !output.is_finite() || output.abs() > 1e12 {
            break;
        }
        let arriving = step
            .checked_sub(delay)
            .map_or(0., |then| trace.inputs[then]);
        let pushed = (events.push)(step as f64 * pace.step);
        sampled.step(&mut state, arriving + pushed);
    }
    trace
}

/// Whether the loop settles without limits, from how its movement shrinks.
pub fn is_stable(design: &Design, duration: f64) -> Result<bool> {
    // Three times as long, in the same steps: longer steps would be a delay that
    // the loop does not have.
    let mut pace = Pace::of(design, duration);
    pace.duration *= 3.;
    let sampled = design.transfer().sampled(pace.step);
    let sample = pace.step * pace.steps_per_sample as f64;
    let mut runner = runner(design, Limits::default(), sample)?;
    let mut nudged = design.clone();
    if nudged.test.reference == 0. {
        nudged.test.reference = 1.;
    }
    let trace = simulate(&nudged, &sampled, &mut runner, pace, 0., 0.);
    let third = trace.outputs.len() / 3;
    let span = |part: &[f64]| {
        let lowest = part.iter().copied().fold(f64::INFINITY, f64::min);
        part.iter().copied().fold(-f64::INFINITY, f64::max) - lowest
    };
    if trace
        .outputs
        .last()
        .is_none_or(|last| last.abs() > 1e11 || !last.is_finite())
    {
        return Ok(false);
    }
    let (middle, last) = (
        span(&trace.outputs[third..2 * third]),
        span(&trace.outputs[2 * third..]),
    );
    Ok(last < middle * 0.9999 || last < 1e-6 * nudged.test.reference.abs())
}

/// The loop from the error to the output of the plant, for waves.
pub struct Waves {
    /// In rad/s.
    pub frequencies: Vec<f64>,
    /// What each wave becomes on its way around the loop, and in the plant.
    pub values: Vec<Complex>,
    pub plant: Vec<Complex>,
    pub sizes: Vec<f64>,
    /// In degrees, without jumps.
    pub phases: Vec<f64>,
    pub crossover: Option<f64>,
    /// How much the phase can fall before the loop becomes unstable, in degrees.
    pub phase_margin: Option<f64>,
    /// By which factor the gain can grow, and at which frequency it matters.
    pub gain_margin: Option<[f64; 2]>,
    /// How much a disturbance grows at the worst frequency.
    pub sensitivity: f64,
    /// How much of the noise of the sensor reaches the output of the
    /// controller at the worst frequency.
    pub noise_gain: f64,
}

/// The phase without jumps. A start above 90 degrees belongs to a whole turn
/// less, as for a plant that falls over by itself.
pub fn unwrapped(phases: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut last: Option<f64> = None;
    phases
        .map(|phase| {
            let near = last.unwrap_or(-90.);
            let phase = phase - ((phase - near) / 360.).round() * 360.;
            last = Some(phase);
            phase
        })
        .collect()
}

pub fn waves(design: &Design, plant: &Transfer) -> Waves {
    let sample = design
        .is_discrete()
        .then_some(design.controller.sample_time);
    let slowest = plant.slowest();
    let fastest = plant
        .speeds()
        .iter()
        .fold(slowest, |most, pole| most.max(pole.abs()));
    let (low, mut high) = (slowest * 1e-2, fastest * 1e3);
    if let Some(sample) = sample {
        high = PI / sample * 0.999;
    }
    let low = low.min(high * 1e-3);
    let sampled = sample.map(|sample| (plant.sampled(sample), sample));
    let steps = sample.map(|sample| Steps::of(&design.controller, Limits::default(), sample));
    let compensator = design.compensator().ok().map(|compensator| match sample {
        Some(sample) => compensator.stepped(sample),
        None => compensator.shape(),
    });
    let plant_at = |frequency: f64| match &sampled {
        Some((plant, _)) => plant.at(frequency).unwrap_or_default(),
        None => plant.at(frequency),
    };
    let controller_at = |frequency: f64| {
        let point = match sample {
            Some(sample) => Complex::turn(frequency * sample),
            None => complex(0., frequency),
        };
        match (&compensator, &steps) {
            (Some(shape), _) => shape.at(point),
            (None, Some(steps)) => steps.at(point),
            (None, None) => pid::continuous(&design.controller, frequency),
        }
    };
    let frequencies: Vec<_> = (0..WAVES)
        .map(|index| low * (high / low).powf(index as f64 / (WAVES - 1) as f64))
        .collect();
    let plant: Vec<_> = frequencies.iter().map(|at| plant_at(*at)).collect();
    let controller: Vec<_> = frequencies.iter().map(|at| controller_at(*at)).collect();
    let pairs = plant.iter().zip(&controller);
    let values: Vec<_> = pairs
        .map(|(plant, controller)| *plant * *controller)
        .collect();
    let noise_gain = controller
        .iter()
        .zip(&values)
        .map(|(controller, value)| (*controller / (Complex::from(1.) + *value)).abs())
        .fold(0., f64::max);
    let sizes: Vec<_> = values.iter().map(|value| value.abs()).collect();
    let phases = unwrapped(values.iter().map(|value| value.angle().to_degrees()));
    let sensitivity = values
        .iter()
        .map(|value| 1. / (Complex::from(1.) + *value).abs())
        .fold(0., f64::max);
    let (mut crossover, mut phase_margin, mut gain_margin) = (None, None, None);
    for index in 1..WAVES {
        let share = |from: f64, to: f64, wanted: f64| (wanted - from) / (to - from);
        let between = |from: f64, to: f64, share: f64| from + (to - from) * share;
        let [before, after] = [sizes[index - 1].ln(), sizes[index].ln()];
        if (before > 0.) != (after > 0.) {
            let share = share(before, after, 0.);
            let margin = 180. + between(phases[index - 1], phases[index], share);
            if phase_margin.is_none_or(|least: f64| margin.abs() < least.abs()) {
                phase_margin = Some(margin);
                crossover = Some(between(frequencies[index - 1], frequencies[index], share));
            }
        }
        let turns = |phase: f64| ((phase + 180.) / 360.).floor();
        if turns(phases[index - 1]) != turns(phases[index])
            && (phases[index] - phases[index - 1]).abs() < 180.
        {
            let edge = turns(phases[index - 1]).max(turns(phases[index])) * 360. - 180.;
            let share = share(phases[index - 1], phases[index], edge);
            let factor = (-between(before, after, share)).exp();
            let is_worse =
                gain_margin.is_none_or(|[least, _]: [f64; 2]| factor.ln().abs() < least.ln().abs());
            if is_worse {
                let frequency = between(frequencies[index - 1], frequencies[index], share);
                gain_margin = Some([factor, frequency]);
            }
        }
    }
    Waves {
        frequencies,
        values,
        plant,
        noise_gain,
        sizes,
        phases,
        crossover,
        phase_margin,
        gain_margin,
        sensitivity,
    }
}

/// What a person wants to know about an answer to a step.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub rise_time: Option<f64>,
    /// In percent of the step.
    pub overshoot: f64,
    pub settling_time: Option<f64>,
    pub steady_error: f64,
    pub largest_input: f64,
    /// How far the disturbance pushes the output away.
    pub deviation: f64,
}

pub fn facts(trace: &Trace, reference: f64, is_disturbed: bool) -> Facts {
    let half = trace.outputs.len() / 2;
    let end = if is_disturbed {
        half
    } else {
        trace.outputs.len()
    };
    let first = &trace.outputs[..end];
    let tail = &first[first.len() - first.len() / 10 - 1..];
    let steady = tail.iter().sum::<f64>() / tail.len() as f64;
    let mut facts = Facts {
        steady_error: reference - steady,
        largest_input: trace.inputs.iter().fold(0., |most, it| most.max(it.abs())),
        ..Default::default()
    };
    if is_disturbed {
        let away = trace.outputs[end..]
            .iter()
            .map(|output| (output - steady).abs());
        facts.deviation = away.fold(0., f64::max);
    }
    if reference == 0. || steady == 0. {
        return facts;
    }
    let shares: Vec<_> = first.iter().map(|output| output / steady).collect();
    let reached = |share: f64| shares.iter().position(|it| *it >= share);
    if let (Some(low), Some(high)) = (reached(0.1), reached(0.9)) {
        facts.rise_time = Some(trace.times[high] - trace.times[low]);
    }
    let highest = shares.iter().copied().fold(0., f64::max);
    facts.overshoot = ((highest - 1.) * 100.).max(0.);
    let last_outside = shares.iter().rposition(|share| (share - 1.).abs() > 0.02);
    facts.settling_time = match last_outside {
        Some(last) if last + 1 >= shares.len() * 19 / 20 => None,
        Some(last) => Some(trace.times[last + 1]),
        None => Some(0.),
    };
    facts
}
