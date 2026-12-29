//! Finds the controller that best reaches a goal within limits.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Controller, Design, Kind,
    linear::{Root, roots_text, tidy},
    plant::Transfer,
    response::{Facts, Pace, facts, is_stable, runner, simulate, waves},
    tune::{Style, compared, tune},
};
use crate::{
    Result,
    chart::{Chart, Line, Tone},
    fields::{rounded, with_unit},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Aim {
    /// The least error after a disturbance.
    #[default]
    Disturbance,
    /// The least error after a new wanted value.
    Following,
    Both,
}

/// What a good controller is for this person.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Goals {
    pub aim: Aim,
    /// In percent.
    pub overshoot: Option<f64>,
    /// In seconds.
    pub settling_time: Option<f64>,
    pub output: Option<f64>,
    pub sensitivity: Option<f64>,
    pub noise_gain: Option<f64>,
    /// How much the gain and the speed of the plant can differ, in percent.
    pub variation: f64,
}

impl Default for Goals {
    fn default() -> Self {
        Self {
            aim: Aim::Disturbance,
            overshoot: Some(10.),
            settling_time: None,
            output: None,
            sensitivity: Some(1.8),
            noise_gain: None,
            variation: 10.,
        }
    }
}

const NAMES: [&str; 5] = [
    "Overshoot",
    "Settling time",
    "Largest output",
    "Sensitivity",
    "Noise gain",
];
const UNITS: [&str; 5] = ["%", "s", "", "", ""];

impl Goals {
    fn limits(&self) -> [Option<f64>; 5] {
        [
            self.overshoot,
            self.settling_time,
            self.output,
            self.sensitivity,
            self.noise_gain,
        ]
    }

    /// The damping ratio that keeps the overshoot of a second order system.
    pub fn damping(&self) -> Option<f64> {
        let share = self.overshoot.filter(|overshoot| *overshoot > 0.)? / 100.;
        let size = -share.ln();
        Some(size / size.hypot(std::f64::consts::PI))
    }

    /// Whether the values keep each limit that is set.
    pub fn readings(&self, values: &[Option<f64>; 5]) -> Vec<String> {
        let rows = self.limits().into_iter().zip(values).enumerate();
        rows.filter_map(|(index, (limit, value))| {
            let limit = limit?;
            let (name, unit) = (NAMES[index], UNITS[index]);
            let value = (*value)?;
            let shown = if value.is_finite() {
                with_unit(value, unit)
            } else {
                "too long".into()
            };
            let sign = if value <= limit * 1.0001 {
                "✓"
            } else {
                "✗"
            };
            let limit = with_unit(limit, unit);
            Some(format!("{sign} {name}: {shown} (at most {limit})"))
        })
        .collect()
    }
}

/// The values that the goals limit, in their order.
pub fn measured(facts: &Facts, waves: Option<(f64, f64)>) -> [Option<f64>; 5] {
    [
        Some(facts.overshoot),
        Some(facts.settling_time.unwrap_or(f64::INFINITY)),
        Some(facts.largest_input),
        waves.map(|(sensitivity, _)| sensitivity),
        waves.map(|(_, noise_gain)| noise_gain),
    ]
}

/// How a controller does on all plants that are possible.
struct Judgement {
    aim: f64,
    worst: [Option<f64>; 5],
}

struct Judge {
    design: Design,
    plants: Vec<Transfer>,
    duration: f64,
}

impl Judge {
    fn new(design: &Design) -> Self {
        let mut design = design.clone();
        if design.test.reference == 0. {
            design.test.reference = 1.;
        }
        if design.test.disturbance == 0. {
            design.test.disturbance = 0.5 * design.test.reference;
        }
        design.test.noise = 0.;
        let plant = design.transfer();
        let mut plants = vec![plant.clone()];
        let share = design.goals.variation / 100.;
        if share > 0. {
            for gain in [1. - share, 1. + share] {
                for speed in [1. - share, 1. + share] {
                    plants.push(plant.varied(gain, speed));
                }
            }
        }
        Self {
            duration: compared(&plant),
            design,
            plants,
        }
    }

    /// Nothing if the loop is unstable with one of the plants.
    fn judge(&self, controller: &Controller) -> Option<Judgement> {
        let mut design = self.design.clone();
        design.controller = controller.clone();
        design.check_controller().ok()?;
        let is_linear = controller.kind != Kind::Mpc;
        let mut judgement = Judgement {
            aim: 0.,
            worst: [None; 5],
        };
        for (index, plant) in self.plants.iter().enumerate() {
            if is_linear && !design.is_closed_loop_stable(plant)? {
                return None;
            }
            let pace = Pace::of(&design, self.duration);
            let sampled = plant.sampled(pace.step);
            let sample = pace.step * pace.steps_per_sample as f64;
            let mut runner = runner(&design, design.limits, sample).ok()?;
            let test = &design.test;
            let trace = simulate(&design, &sampled, &mut runner, pace, test.disturbance, 0.);
            let reference = test.reference;
            if trace.outputs.last()?.abs() > 1e4 * reference.abs() {
                return None;
            }
            let half = trace.outputs.len() / 2;
            let error = |part: &[f64]| -> f64 {
                let sum: f64 = part
                    .iter()
                    .enumerate()
                    .map(|(step, output)| {
                        // What lasts counts more, without which a small error
                        // could stay.
                        let share = step as f64 / half as f64;
                        (1. + 4. * share) * (output - reference).abs()
                    })
                    .sum();
                sum * pace.step
            };
            if index == 0 {
                let (first, second) = trace.outputs.split_at(half);
                judgement.aim = match design.goals.aim {
                    Aim::Disturbance => error(second),
                    Aim::Following => error(first),
                    Aim::Both => error(first) + error(second),
                };
            }
            let facts = facts(&trace, reference, true);
            let waves = is_linear.then(|| {
                let waves = waves(&design, plant);
                (waves.sensitivity, waves.noise_gain)
            });
            for (worst, value) in judgement.worst.iter_mut().zip(measured(&facts, waves)) {
                *worst = match (*worst, value) {
                    (Some(worst), Some(value)) => Some(f64::max(worst, value)),
                    (worst, value) => worst.or(value),
                };
            }
        }
        Some(judgement)
    }

    /// By how much each limit is missed, as a share of it.
    fn excess(&self, judgement: &Judgement) -> [f64; 5] {
        let limits = self.design.goals.limits();
        std::array::from_fn(|index| match (limits[index], judgement.worst[index]) {
            (Some(limit), Some(value)) => {
                // Half a percent of overshoot does not matter for a limit of
                // zero.
                let room = if index == 0 {
                    limit.max(0.5)
                } else {
                    limit.max(1e-9)
                };
                ((value.min(1e3 * room) - room) / room).max(0.)
            }
            _ => 0.,
        })
    }

    fn cost(&self, controller: &Controller, unit: f64) -> f64 {
        let Some(judgement) = self.judge(controller) else {
            return f64::INFINITY;
        };
        let excess: f64 = self.excess(&judgement).iter().sum();
        let cost = judgement.aim / unit * (1. + 5. * excess) + 20. * excess;
        if cost.is_finite() {
            cost
        } else {
            f64::INFINITY
        }
    }
}

/// The values of a controller that can be changed, as numbers without limits.
fn unknowns(controller: &Controller) -> Vec<f64> {
    let gain = |value: f64| (value != 0.).then(|| value.abs().ln());
    match (&controller.kind, &controller.compensator) {
        (Kind::Pid, _) => {
            let gains = [
                controller.proportional,
                controller.integral,
                controller.derivative,
            ];
            let mut unknowns: Vec<_> = gains.into_iter().filter_map(gain).collect();
            if controller.derivative != 0. {
                unknowns.push(controller.filter.ln());
            }
            unknowns
        }
        (Kind::Mpc, _) => vec![controller.smoothness.ln()],
        (Kind::Compensator, Some(compensator)) => {
            let mut unknowns = vec![compensator.gain.abs().ln()];
            for root in compensator.zeros.iter().chain(&compensator.poles) {
                match (compensator.is_sampled, root.im) {
                    _ if is_fixed(root, compensator.is_sampled) => {}
                    (false, None) => unknowns.push(root.re.abs().ln()),
                    // Between zero and one, both ends far away.
                    (true, None) => unknowns.push((root.re / (1. - root.re)).ln()),
                    (_, Some(im)) => unknowns.extend([root.re, im]),
                }
            }
            unknowns
        }
        (Kind::Compensator, None) => Vec::new(),
    }
}

/// Integrators and unusual roots are there on purpose.
fn is_fixed(root: &Root, is_sampled: bool) -> bool {
    if is_sampled {
        root.im.is_none() && !(1e-6..1. - 1e-6).contains(&root.re)
    } else {
        root.im.is_none() && root.re >= 0.
    }
}

fn with_unknowns(controller: &Controller, unknowns: &[f64]) -> Controller {
    let mut changed = controller.clone();
    let mut unknowns = unknowns.iter().copied();
    let mut next = || unknowns.next().unwrap_or_default();
    match changed.kind {
        Kind::Pid => {
            for gain in [
                &mut changed.proportional,
                &mut changed.integral,
                &mut changed.derivative,
            ] {
                if *gain != 0. {
                    *gain = next().exp() * gain.signum();
                }
            }
            if changed.derivative != 0. {
                // A derivative without a filter only amplifies noise.
                let time = (changed.derivative / changed.proportional).abs();
                changed.filter = next().exp().max(time / 20.);
            }
        }
        Kind::Mpc => changed.smoothness = next().exp().clamp(1e-6, 1e3),
        Kind::Compensator => {
            if let Some(compensator) = &mut changed.compensator {
                let is_sampled = compensator.is_sampled;
                compensator.gain = next().exp() * compensator.gain.signum();
                for root in compensator.zeros.iter_mut().chain(&mut compensator.poles) {
                    if is_fixed(root, is_sampled) {
                        continue;
                    }
                    root.re = match (is_sampled, root.im) {
                        (false, None) => next().exp() * root.re.signum(),
                        (true, None) => 1. / (1. + (-next()).exp()),
                        (_, Some(_)) => next(),
                    };
                    if let Some(im) = &mut root.im {
                        *im = next().abs();
                    }
                }
            }
        }
    }
    changed
}

/// Moves the corners of a simplex downhill (Nelder and Mead).
fn least(
    cost: &mut dyn FnMut(&[f64]) -> f64,
    start: &[f64],
    steps: &[f64],
    rounds: usize,
) -> (Vec<f64>, f64) {
    let count = start.len();
    let mut corners: Vec<(Vec<f64>, f64)> = (0..=count)
        .map(|index| {
            let mut corner = start.to_vec();
            if let Some(value) = index.checked_sub(1).map(|index| &mut corner[index]) {
                *value += steps[index - 1];
            }
            let height = cost(&corner);
            (corner, height)
        })
        .collect();
    for _ in 0..rounds {
        corners.sort_by(|a, b| a.1.total_cmp(&b.1));
        let worst = corners[count].clone();
        if (worst.1 - corners[0].1).abs() < 1e-5 * corners[0].1.abs() {
            break;
        }
        let middle: Vec<_> = (0..count)
            .map(|axis| corners[..count].iter().map(|(at, _)| at[axis]).sum::<f64>() / count as f64)
            .collect();
        let mut moved = |factor: f64| {
            let at: Vec<_> = middle
                .iter()
                .zip(&worst.0)
                .map(|(middle, worst)| middle + factor * (middle - worst))
                .collect();
            let height = cost(&at);
            (at, height)
        };
        let mirrored = moved(1.);
        let better = if mirrored.1 < corners[0].1 {
            let further = moved(2.);
            if further.1 < mirrored.1 {
                further
            } else {
                mirrored
            }
        } else if mirrored.1 < corners[count - 1].1 {
            mirrored
        } else {
            moved(if mirrored.1 < worst.1 { 0.5 } else { -0.5 })
        };
        if better.1 < worst.1 {
            corners[count] = better;
            continue;
        }
        let best = corners[0].0.clone();
        for (at, height) in corners.iter_mut().skip(1) {
            for (value, best) in at.iter_mut().zip(&best) {
                *value = (*value + best) / 2.;
            }
            *height = cost(at);
        }
    }
    corners.sort_by(|a, b| a.1.total_cmp(&b.1));
    corners.swap_remove(0)
}

/// Controllers from which the search can begin.
fn starts(design: &Design) -> Vec<Controller> {
    let mut starts = vec![design.controller.clone()];
    let own = &design.controller;
    if own.kind == Kind::Compensator {
        for power in [-3, -2, -1, 1, 2, 3] {
            let mut start = own.clone();
            if let Some(compensator) = &mut start.compensator {
                compensator.gain *= 4_f64.powi(power);
            }
            starts.push(start);
        }
        return starts;
    }
    for style in [Style::Calm, Style::Balanced, Style::Fast] {
        let mut tuned = design.clone();
        // A style that finds nothing is only one start less.
        if tune(&mut tuned, style).is_err() {
            continue;
        }
        let mut start = tuned.controller;
        // A gain that a person set to zero is a choice.
        for (gain, own) in [
            (&mut start.proportional, own.proportional),
            (&mut start.integral, own.integral),
            (&mut start.derivative, own.derivative),
        ] {
            if own == 0. {
                *gain = 0.;
            }
        }
        if own.kind == Kind::Mpc {
            start.sample_time = own.sample_time;
            start.horizon = own.horizon;
            start.moves = own.moves;
        }
        starts.push(start);
    }
    starts
}

fn tidied(mut controller: Controller) -> Controller {
    let digits = |value: &mut f64| *value = format!("{value:.3e}").parse().unwrap_or(*value);
    digits(&mut controller.proportional);
    digits(&mut controller.integral);
    digits(&mut controller.derivative);
    digits(&mut controller.filter);
    digits(&mut controller.smoothness);
    if let Some(compensator) = &mut controller.compensator {
        digits(&mut compensator.gain);
        for root in compensator.zeros.iter_mut().chain(&mut compensator.poles) {
            *root = Root {
                re: tidy(root.re),
                im: root.im.map(tidy),
            };
        }
    }
    controller
}

fn shown_values(controller: &Controller) -> Vec<(&'static str, String)> {
    match (&controller.kind, &controller.compensator) {
        (Kind::Pid, _) => vec![
            ("Proportional", rounded(controller.proportional)),
            ("Integral", rounded(controller.integral)),
            ("Derivative", rounded(controller.derivative)),
            ("Derivative Filter", with_unit(controller.filter, "s")),
        ],
        (Kind::Mpc, _) => vec![("Smoothness", rounded(controller.smoothness))],
        (Kind::Compensator, Some(compensator)) => vec![
            ("Gain", rounded(compensator.gain)),
            ("Zeros", roots_text(&compensator.zeros)),
            ("Poles", roots_text(&compensator.poles)),
        ],
        (Kind::Compensator, None) => Vec::new(),
    }
}

pub fn optimise(design: &Design) -> Result<Value> {
    let judge = Judge::new(design);
    let starts = starts(design);
    let unit = starts
        .iter()
        .filter_map(|start| judge.judge(start))
        .map(|judgement| judgement.aim)
        .fold(f64::INFINITY, f64::min);
    if !unit.is_finite() {
        return Err(if design.goals.variation > 0. {
            "No start was found that is stable for every plant within the variation. Allow less variation, or tune the controller first."
        } else {
            "No start was found that is stable. Tune the controller first, or change its poles and zeros."
        }
        .into());
    }
    let unit = unit.max(1e-12);
    let mut ranked: Vec<_> = starts
        .into_iter()
        .map(|start| (judge.cost(&start, unit), start))
        .collect();
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut best_cost, mut best) = ranked.swap_remove(0);
    // A second search from the end of the first gets out of corners.
    for (size, rounds) in [(0.4, 110), (0.15, 70)] {
        let start = unknowns(&best);
        let steps: Vec<_> = start
            .iter()
            .map(|value| match best.kind {
                Kind::Compensator if value.abs() > 20. => size * value.abs() * 0.5,
                _ => size,
            })
            .collect();
        let mut cost = |at: &[f64]| judge.cost(&with_unknowns(&best, at), unit);
        let (found, height) = least(&mut cost, &start, &steps, rounds);
        if height < best_cost {
            (best_cost, best) = (height, with_unknowns(&best, &found));
        }
    }
    let rounded_best = tidied(best.clone());
    if judge.cost(&rounded_best, unit) <= best_cost * 1.02 {
        best = rounded_best;
    }
    let mut after = design.clone();
    after.controller = best.clone();
    after.test.duration = None;
    let judgement = judge
        .judge(&best)
        .ok_or("The controller that was found is not stable.")?;
    if !is_stable(&after, judge.duration)? {
        return Err("The controller that was found is not stable in the simulation.".into());
    }
    let before = judge.judge(&design.controller);
    let limits = design.goals.limits();
    let mut notes = Vec::new();
    let excess = judge.excess(&judgement);
    let is_missed = |index: &usize| excess[*index] > 0.01;
    let is_binding = |index: &usize| {
        let (limit, value) = (limits[*index], judgement.worst[*index]);
        limit
            .zip(value)
            .is_some_and(|(limit, value)| value > limit * 0.97)
    };
    let names = |indexes: Vec<usize>| {
        let names: Vec<_> = indexes.iter().map(|index| NAMES[*index]).collect();
        names.join(", ")
    };
    let missed: Vec<_> = (0..5).filter(is_missed).collect();
    let binding: Vec<_> = (0..5)
        .filter(|index| is_binding(index) && !is_missed(index))
        .collect();
    if !missed.is_empty() {
        notes.push(format!(
            "No controller was found that keeps: {}. This one comes closest.",
            names(missed)
        ));
    }
    if !binding.is_empty() {
        notes.push(format!(
            "What stops it from getting better: {}.",
            names(binding)
        ));
    }
    if design.goals.variation > 0. {
        notes.push(format!(
            "The values are the worst of five plants whose gain and speed differ by up to {}%.",
            rounded(design.goals.variation)
        ));
    }
    let mut rows: Vec<_> = shown_values(&design.controller)
        .into_iter()
        .zip(shown_values(&best))
        .map(|((name, before), (_, after))| json!({ "name": name, "before": before, "after": after }))
        .collect();
    let mut row = |name: &str, before: Option<f64>, after: Option<f64>, unit: &str| {
        let text = |value: Option<f64>| match value {
            Some(value) if value.is_finite() => with_unit(value, unit),
            Some(_) => "too long".into(),
            None => "–".into(),
        };
        rows.push(json!({ "name": name, "before": text(before), "after": text(after) }));
    };
    let aim = before
        .as_ref()
        .map(|before| 100. * before.aim / judgement.aim.max(1e-12));
    row("Error over time", aim, Some(100.), "%");
    for index in 0..5 {
        let before = before.as_ref().and_then(|before| before.worst[index]);
        if judgement.worst[index].is_some() {
            row(NAMES[index], before, judgement.worst[index], UNITS[index]);
        }
    }
    if before.is_none() {
        notes.insert(
            0,
            "The controller so far is unstable, at least for some of the plants.".into(),
        );
    }
    let is_unchanged = before.is_some() && best == design.controller;
    if is_unchanged {
        notes.insert(
            0,
            "The controller is already the best one that was found.".into(),
        );
    }
    Ok(json!({
        "rows": rows,
        "notes": notes,
        "chart": compared_chart(design, &after)?,
        "controller": crate::write(&best)?,
        "is_unchanged": is_unchanged,
    }))
}

fn compared_chart(before: &Design, after: &Design) -> Result<Chart> {
    let duration = after.shown_duration();
    let line = |design: &Design, name, tone| -> Result<Line> {
        let pace = Pace::of(design, duration);
        let sampled = design.transfer().sampled(pace.step);
        let sample = pace.step * pace.steps_per_sample as f64;
        let mut runner = runner(design, design.limits, sample)?;
        let trace = simulate(
            design,
            &sampled,
            &mut runner,
            pace,
            design.test.disturbance,
            0.,
        );
        let points = trace.times.iter().zip(&trace.outputs);
        Ok(Line::new(
            name,
            tone,
            points.map(|(time, output)| [*time, *output]).collect(),
        ))
    };
    let after = line(after, "After", Tone::Main)?;
    let before = line(before, "Before", Tone::Muted)?;
    let title = "Response";
    let mut chart = Chart::new(
        "response",
        title,
        ("Time", "s"),
        ("Output of the plant", ""),
        vec![after.clone()],
    );
    // An unstable controller must not hide the other one.
    let [lowest, highest] = [chart.up.lowest, chart.up.highest];
    let room = highest - lowest;
    chart.lines.push(before);
    chart.up.lowest = lowest - room * 0.3;
    chart.up.highest = highest + room * 0.3;
    Ok(chart)
}
