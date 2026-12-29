//! The plots of a loop.

use std::f64::consts::TAU;

use super::{
    Design, Kind,
    linear::{Root, Zpk},
    plant::Transfer,
    response::{Events, Pace, Trace, Waves, follow, runner},
};
use crate::{
    Result,
    chart::{Chart, Handle, Line, Shape, Tone},
    fields::with_unit,
    numbers::{Complex, complex},
};

pub const PLOTS: &[(&str, &str)] = &[
    ("response", "Response"),
    ("controller", "Controller Output"),
    ("ramp", "Ramp Response"),
    ("disturbance", "Disturbance Response"),
    ("locus", "Root Locus"),
    ("map", "Poles and Zeros"),
    ("gain", "Bode: Gain"),
    ("phase", "Bode: Phase"),
    ("nyquist", "Nyquist"),
    ("nichols", "Nichols"),
    ("sensitivity", "Sensitivity"),
];

pub const LAYOUTS: &[(&str, &[&str])] = &[
    ("Everyday", &["response", "controller", "gain", "phase"]),
    (
        "Over Time",
        &["response", "controller", "ramp", "disturbance"],
    ),
    ("Root Locus", &["locus", "response", "gain", "phase"]),
    ("Frequency", &["gain", "phase", "nyquist", "nichols"]),
    (
        "Robustness",
        &["sensitivity", "nyquist", "disturbance", "controller"],
    ),
];

/// How many gains the root locus tries between nothing and very much.
const GAINS: usize = 160;
const MOST_GAINS: usize = 900;
const SMALLEST_GAIN: f64 = 1e-5;

fn points(times: &[f64], values: &[f64]) -> Vec<[f64; 2]> {
    let pairs = times.iter().zip(values);
    pairs.map(|(time, value)| [*time, *value]).collect()
}

pub fn response(design: &Design, trace: &Trace) -> Chart {
    let end = trace.times.last().copied().unwrap_or(1.);
    let wanted = design.test.reference;
    Chart::new(
        "response",
        "Response",
        ("Time", "s"),
        ("Output of the plant", ""),
        vec![
            Line::new("Wanted", Tone::Muted, vec![[0., wanted], [end, wanted]]),
            Line::new("Output", Tone::Main, points(&trace.times, &trace.outputs)),
        ],
    )
}

pub fn controller(design: &Design, trace: &Trace) -> Chart {
    let end = trace.times.last().copied().unwrap_or(1.);
    let output = points(&trace.times, &trace.inputs);
    let mut lines = vec![Line::new("Controller", Tone::Second, output)];
    for (name, limit) in [
        ("Lowest", design.limits.lowest),
        ("Highest", design.limits.highest),
    ] {
        lines.extend(
            limit.map(|limit| Line::new(name, Tone::Limit, vec![[0., limit], [end, limit]])),
        );
    }
    Chart::new(
        "controller",
        "Controller Output",
        ("Time", "s"),
        ("Output of the controller", ""),
        lines,
    )
}

fn followed(
    design: &Design,
    duration: f64,
    wanted: &dyn Fn(f64) -> f64,
    push: f64,
) -> Result<Trace> {
    let pace = Pace::of(design, duration);
    let sampled = design.transfer().sampled(pace.step);
    let sample = pace.step * pace.steps_per_sample as f64;
    let mut runner = runner(design, design.limits, sample)?;
    let events = Events {
        wanted,
        push: &|_| push,
        noise: 0.,
    };
    Ok(follow(&sampled, &mut runner, pace, &events))
}

pub fn ramp(design: &Design, duration: f64) -> Result<Chart> {
    let slope = match design.test.reference {
        0. => 1.,
        reference => reference,
    } / duration;
    let trace = followed(design, duration, &|time| slope * time, 0.)?;
    let end = trace.times.last().copied().unwrap_or(duration);
    let wanted = vec![[0., 0.], [end, slope * end]];
    Ok(Chart::new(
        "ramp",
        "Ramp Response",
        ("Time", "s"),
        ("Output of the plant", ""),
        vec![
            Line::new("Wanted", Tone::Muted, wanted),
            Line::new("Output", Tone::Main, points(&trace.times, &trace.outputs)),
        ],
    ))
}

pub fn disturbance(design: &Design, duration: f64) -> Result<Chart> {
    let push = match design.test.disturbance {
        0. => 1.,
        disturbance => disturbance,
    };
    let trace = followed(design, duration / 2., &|_| 0., push)?;
    let title = format!("Disturbance of {}", crate::fields::rounded(push));
    Ok(Chart::new(
        "disturbance",
        &title,
        ("Time", "s"),
        ("Output of the plant", ""),
        vec![Line::new(
            "Output",
            Tone::Main,
            points(&trace.times, &trace.outputs),
        )],
    ))
}

fn decibel(size: f64) -> f64 {
    20. * size.max(1e-12).log10()
}

/// Where a root of the controller acts, in rad/s.
fn speed_of(root: Root, sample: Option<f64>) -> f64 {
    match sample {
        Some(sample) => (root.upper().ln() * (1. / sample).into()).abs(),
        None => root.upper().abs(),
    }
}

pub fn bode(design: &Design, waves: &Waves) -> [Chart; 2] {
    let line = |values: Vec<f64>| points(&waves.frequencies, &values);
    let across = ("Frequency", "rad/s");
    let ends = [
        waves.frequencies[0],
        waves.frequencies[waves.frequencies.len() - 1],
    ];
    let level = |value: f64| ends.map(|end| [end, value]).to_vec();
    let sizes = waves.sizes.iter().map(|size| decibel(*size)).collect();
    let mut size = Chart::new(
        "gain",
        "Loop Gain",
        across,
        ("Gain", "dB"),
        vec![
            Line::new("One", Tone::Muted, level(0.)),
            Line::new("Gain", Tone::Main, line(sizes)),
        ],
    )
    .logarithmic()
    .between(-80., 80.);
    let mut phase = Chart::new(
        "phase",
        "Loop Phase",
        across,
        ("Phase", "°"),
        vec![
            Line::new("−180°", Tone::Muted, level(-180.)),
            Line::new("Phase", Tone::Second, line(waves.phases.clone())),
        ],
    )
    .logarithmic()
    .between(-360., 90.);
    if let Some((crossover, margin)) = waves.crossover.zip(waves.phase_margin) {
        size = size.handle(Handle::new("gain", Shape::Square, [crossover, 0.]));
        phase = phase.mark(format!("{margin:.0}°"), [crossover, margin - 180.]);
    }
    if let Some([factor, frequency]) = waves.gain_margin {
        let below = -decibel(factor);
        size = size.mark(format!("{:.1} dB", -below), [frequency, below]);
    }
    if let Ok(compensator) = design.compensator() {
        let sample = compensator
            .is_sampled
            .then_some(design.controller.sample_time);
        let size_at = |speed: f64| {
            let after = waves.frequencies.iter().position(|at| *at >= speed)?;
            Some(decibel(waves.sizes[after]))
        };
        for (kind, shape, roots) in [
            ("zero", Shape::Circle, &compensator.zeros),
            ("pole", Shape::Cross, &compensator.poles),
        ] {
            for (index, root) in roots.iter().enumerate() {
                let speed = speed_of(*root, sample);
                if let Some(height) = size_at(speed).filter(|_| speed >= ends[0]) {
                    let id = format!("{kind}-{index}");
                    size = size.handle(Handle::new(id, shape, [speed, height]));
                }
            }
        }
    }
    [size, phase]
}

/// Plots of complex numbers do not grow with what is far away.
fn framed(mut chart: Chart, across: [f64; 2], up: [f64; 2]) -> Chart {
    [chart.across.lowest, chart.across.highest] = across;
    [chart.up.lowest, chart.up.highest] = up;
    chart.is_map = true;
    chart
}

fn circle(center: f64, radius: f64) -> Vec<[f64; 2]> {
    (0..=90)
        .map(|step| {
            let turn = Complex::turn(f64::from(step) / 90. * TAU);
            [center + radius * turn.re, radius * turn.im]
        })
        .collect()
}

pub fn nyquist(design: &Design, waves: &Waves) -> Chart {
    let upper = waves.values.iter().map(|value| [value.re, value.im]);
    let lower = waves.values.iter().map(|value| [value.re, -value.im]);
    let mut lines = vec![
        Line::curve("Loop", Tone::Main, upper.collect()),
        Line::curve("Mirrored", Tone::Muted, lower.collect()),
    ];
    if let Some(sensitivity) = design.goals.sensitivity {
        lines.push(Line::curve(
            "Sensitivity Goal",
            Tone::Limit,
            circle(-1., 1. / sensitivity),
        ));
    }
    let chart = Chart::new("nyquist", "Nyquist", ("Real", ""), ("Imaginary", ""), lines);
    let mut chart = framed(chart, [-3., 1.5], [-2., 2.]);
    chart.is_even = true;
    chart.shape("−1", Shape::Cross, [-1., 0.])
}

pub fn nichols(design: &Design, waves: &Waves) -> Chart {
    let loop_points = waves.phases.iter().zip(&waves.sizes);
    let loop_points = loop_points.map(|(phase, size)| [*phase, decibel(*size)]);
    let mut lines = vec![Line::curve("Loop", Tone::Main, loop_points.collect())];
    if let Some(sensitivity) = design.goals.sensitivity {
        // Where the loop is this close to -1.
        let edge = circle(-1., 1. / sensitivity).into_iter().map(|[re, im]| {
            let angle = im.atan2(re).to_degrees();
            let angle = if angle > 0. { angle - 360. } else { angle };
            [angle, decibel(re.hypot(im))]
        });
        lines.push(Line::curve("Sensitivity Goal", Tone::Limit, edge.collect()));
    }
    let chart = Chart::new("nichols", "Nichols", ("Phase", "°"), ("Gain", "dB"), lines);
    let near = waves
        .phases
        .iter()
        .zip(&waves.sizes)
        .filter(|(_, size)| (-40. ..=40.).contains(&decibel(**size)))
        .map(|(phase, _)| *phase);
    let (lowest, highest) = near.fold((-240., -60.), |(low, high): (f64, f64), phase| {
        (low.min(phase - 10.), high.max(phase + 10.))
    });
    framed(chart, [lowest.max(-540.), highest.min(180.)], [-40., 40.]).shape(
        "−180°, 0 dB",
        Shape::Cross,
        [-180., 0.],
    )
}

/// How the loop answers to the wanted value, to disturbances, and to noise.
pub fn sensitivity(design: &Design, waves: &Waves) -> Chart {
    let all = |of: &dyn Fn(Complex, Complex) -> f64| {
        let values = waves.values.iter().zip(&waves.plant);
        let values: Vec<_> = values
            .map(|(value, plant)| decibel(of(*value, *plant)))
            .collect();
        points(&waves.frequencies, &values)
    };
    let one = Complex::from(1.);
    let mut lines = vec![
        Line::new(
            "Error",
            Tone::Main,
            all(&|value, _| 1. / (one + value).abs()),
        ),
        Line::new(
            "Output",
            Tone::Second,
            all(&|value, _| (value / (one + value)).abs()),
        ),
        Line::new(
            "Disturbance",
            Tone::Third,
            all(&|value, plant| (plant / (one + value)).abs()),
        ),
        Line::new(
            "Noise",
            Tone::Fourth,
            all(&|value, plant| (value / plant / (one + value)).abs()),
        ),
    ];
    if let Some(goal) = design.goals.sensitivity {
        let ends = [
            waves.frequencies[0],
            waves.frequencies[waves.frequencies.len() - 1],
        ];
        let goal = ends.map(|end| [end, decibel(goal)]).to_vec();
        lines.push(Line::new("Goal", Tone::Limit, goal));
    }
    Chart::new(
        "sensitivity",
        "Sensitivity",
        ("Frequency", "rad/s"),
        ("Gain", "dB"),
        lines,
    )
    .logarithmic()
    .between(-80., 60.)
}

/// A plot around the points that matter. One that is far from all others
/// would shrink them to a dot. Also returns how many are not shown.
fn around(points: &[Complex], sample: Option<f64>) -> ([f64; 2], [f64; 2], usize) {
    if sample.is_some() {
        let left = points.iter().fold(-1., |left: f64, it| left.min(it.re));
        return ([left.max(-2.5) * 1.1, 1.3], [-1.15, 1.15], 0);
    }
    let mut sizes: Vec<_> = points.iter().map(|point| point.abs()).collect();
    sizes.retain(|size| *size > 1e-9);
    sizes.sort_by(f64::total_cmp);
    let mut radius = sizes.first().copied().unwrap_or(1.);
    for size in &sizes {
        if *size > radius * 6. {
            break;
        }
        radius = *size;
    }
    let shown = points.iter().filter(|point| point.abs() <= radius * 1.001);
    let left = shown.clone().fold(0., |left: f64, it| left.min(it.re));
    let right = shown.clone().fold(0., |right: f64, it| right.max(it.re));
    let height = shown.clone().fold(0., |height: f64, it| height.max(it.im));
    let hidden = points.len() - shown.count();
    let room = radius * 0.25;
    let height = height.max(radius * 0.5) + room;
    ([left - room, right + room], [-height, height], hidden)
}

/// Lines of the wanted damping and settling time, in s or in z.
fn goal_lines(design: &Design, sample: Option<f64>, size: f64) -> Vec<Line> {
    let mut lines = Vec::new();
    let turned = |point: Complex| match sample {
        Some(sample) => {
            let turned = Complex::turn(point.im * sample) * (point.re * sample).exp().into();
            [turned.re, turned.im]
        }
        None => [point.re, point.im],
    };
    let reach = sample.map_or(size * 10., |sample| std::f64::consts::PI / sample);
    if let Some(damping) = design.goals.damping() {
        for side in [1., -1.] {
            let along = (0..=60).map(|step| {
                let im = reach * f64::from(step) / 60.;
                turned(complex(
                    -im * damping / (1. - damping * damping).sqrt(),
                    im * side,
                ))
            });
            lines.push(Line::curve("", Tone::Limit, along.collect()));
        }
    }
    if let Some(time) = design.goals.settling_time {
        // Within 2% after four time constants.
        let edge =
            (-60..=60).map(|step| turned(complex(-4. / time, reach * f64::from(step) / 60.)));
        lines.push(Line::curve("", Tone::Limit, edge.collect()));
    }
    lines
}

/// The gains at which the poles are looked for, with more where they move far.
fn branches(shape: &Zpk, size: f64) -> Vec<Vec<[f64; 2]>> {
    let mut lines: Vec<_> = shape
        .poles
        .iter()
        .map(|pole| vec![[pole.re, pole.im]])
        .collect();
    let mut last_gain = 0.;
    let mut last = shape.poles.clone();
    for step in 0..=GAINS {
        let share = step as f64 / GAINS as f64;
        let target = SMALLEST_GAIN * SMALLEST_GAIN.powf(-2. * share);
        while last_gain < target && lines.first().is_some_and(|line| line.len() < MOST_GAINS) {
            let mut gain = target;
            let mut next = shape.closed_from(gain, &last);
            for _ in 0..10 {
                let pairs = next.iter().zip(&last);
                let moved = pairs
                    .filter(|(next, last)| next.abs().min(last.abs()) < 4. * size)
                    .fold(0_f64, |most, (next, last)| most.max((*next - *last).abs()));
                if moved < size * 0.04 {
                    break;
                }
                gain = if last_gain == 0. {
                    gain * 0.1
                } else {
                    (gain * last_gain).sqrt()
                };
                next = shape.closed_from(gain, &last);
            }
            for (line, root) in lines.iter_mut().zip(&next) {
                line.push([root.re, root.im]);
            }
            (last_gain, last) = (gain, next);
        }
    }
    lines
}

fn on_map(
    design: &Design,
    id: &'static str,
    title: &str,
    sample: Option<f64>,
    lines: Vec<Line>,
    around_points: &[Complex],
) -> (Chart, usize) {
    let (across, up, hidden) = around(around_points, sample);
    let size = up[1];
    let mut all = lines;
    all.extend(goal_lines(design, sample, size));
    if sample.is_some() {
        all.push(Line::curve("", Tone::Muted, circle(0., 1.)));
    }
    let unit = if sample.is_some() { "" } else { "rad/s" };
    let chart = Chart::new(id, title, ("Real", unit), ("Imaginary", unit), all);
    let mut chart = framed(chart, across, up);
    chart.is_even = true;
    (chart, hidden)
}

fn hidden_note(chart: &mut Chart, hidden: usize) {
    if hidden > 0 {
        chart.title += &format!(" ({hidden} far away)");
    }
}

pub fn locus(design: &Design, plant: &Transfer) -> Option<Chart> {
    let shape = design.loop_shape(plant)?;
    let sample = design
        .is_discrete()
        .then_some(design.controller.sample_time);
    let closed = shape.closed();
    let all: Vec<_> = shape
        .poles
        .iter()
        .chain(&shape.zeros)
        .chain(&closed)
        .copied()
        .collect();
    let (_, up, _) = around(&all, sample);
    let lines = branches(&shape, up[1])
        .into_iter()
        .map(|line| Line::curve("", Tone::Main, line))
        .collect();
    let (mut chart, hidden) = on_map(design, "locus", "Root Locus", sample, lines, &all);
    hidden_note(&mut chart, hidden);
    // The roots of the plant stay where they are.
    let own = design.controller_shape();
    for (roots, own, shape) in [
        (&shape.zeros, &own.zeros, Shape::Circle),
        (&shape.poles, &own.poles, Shape::Cross),
    ] {
        for root in roots {
            let is_own = own.iter().any(|own| (*own - *root).abs() < 1e-9);
            if !is_own {
                chart = chart.shape("", shape, [root.re, root.im]);
            }
        }
    }
    for (id, root, shape) in design.movable_roots() {
        for (point, id) in root.both().zip([id.clone(), id]) {
            chart = chart.handle(Handle::new(id, shape, [point.re, point.im]));
        }
    }
    let movable: Vec<_> = design
        .movable_roots()
        .iter()
        .flat_map(|(_, root, _)| root.both())
        .collect();
    for (roots, shape) in [(&own.zeros, Shape::Circle), (&own.poles, Shape::Cross)] {
        for root in roots {
            if !movable
                .iter()
                .any(|movable| (*movable - *root).abs() < 1e-3 * root.abs().max(1e-6))
            {
                chart = chart.shape("", shape, [root.re, root.im]);
            }
        }
    }
    for pole in closed {
        chart = chart.handle(Handle::new("gain", Shape::Square, [pole.re, pole.im]));
    }
    Some(chart)
}

pub fn map(design: &Design, plant: &Transfer) -> Option<Chart> {
    let shape = design.loop_shape(plant)?;
    let sample = design
        .is_discrete()
        .then_some(design.controller.sample_time);
    let closed = shape.closed();
    let all: Vec<_> = closed.iter().chain(&shape.zeros).copied().collect();
    let title = "Poles and Zeros of the Closed Loop";
    let (mut chart, hidden) = on_map(design, "map", title, sample, Vec::new(), &all);
    hidden_note(&mut chart, hidden);
    for zero in &shape.zeros {
        chart = chart.shape("", Shape::Circle, [zero.re, zero.im]);
    }
    for pole in &closed {
        let speed = match sample {
            Some(sample) => pole.ln() * (1. / sample).into(),
            None => *pole,
        };
        let name = if pole.im > 1e-6 * pole.abs() {
            format!(
                "{}, damping {:.2}",
                with_unit(speed.abs(), "rad/s"),
                -speed.re / speed.abs()
            )
        } else {
            String::new()
        };
        chart = chart.shape(name, Shape::Cross, [pole.re, pole.im]);
    }
    Some(chart)
}

impl Design {
    /// What a person can drag: the roots of a controller with free poles and
    /// zeros, and the zeros of a continuous PID.
    pub fn movable_roots(&self) -> Vec<(String, Root, Shape)> {
        let named = |kind: &str, roots: &[Root], shape| {
            let roots = roots.iter().enumerate();
            roots
                .map(|(index, root)| (format!("{kind}-{index}"), *root, shape))
                .collect::<Vec<_>>()
        };
        match (self.controller.kind, self.compensator()) {
            (Kind::Compensator, Ok(compensator)) => {
                // Roots in s cannot be shown where the loop is drawn in z.
                if compensator.is_sampled != self.is_discrete() {
                    return Vec::new();
                }
                let mut all = named("zero", &compensator.zeros, Shape::Circle);
                all.extend(named("pole", &compensator.poles, Shape::Cross));
                all
            }
            (Kind::Pid, _) if !self.is_discrete() => {
                let shape = super::pid::shape(&self.controller, None);
                let zeros = super::linear::Compensator::of(&shape, false).zeros;
                named("zero", &zeros, Shape::Circle)
            }
            _ => Vec::new(),
        }
    }
}
