//! Designs controllers: PID and prediction (MPC), in continuous and in
//! discrete time.

mod circuit;
mod formula;
mod linear;
mod mechanical;
mod mpc;
mod optimise;
mod pid;
mod plant;
mod plots;
mod response;
mod software;
#[cfg(test)]
mod tests;
mod tune;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Result,
    chart::Chart,
    document::{Moment, Plots, Subject},
    fields::{Field, Kind as FieldKind, Slider, rounded, with_unit},
    numbers::{Complex, complex},
    read,
};
use linear::{BLOCKS, Block, Compensator, Root, Zpk, tidy};
use optimise::{Aim, Goals};
use plant::{Plant, Transfer, polynomial_text, roots_field};
use response::{Pace, Waves, facts, is_stable, runner, simulate, waves};
use tune::Style;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Pid,
    Mpc,
    /// A gain with free poles and zeros.
    Compensator,
}

/// How a rate becomes steps.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    #[default]
    Backward,
    Trapezoid,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Controller {
    pub kind: Kind,
    pub is_discrete: bool,
    /// In seconds.
    pub sample_time: f64,
    pub method: Method,
    pub proportional: f64,
    pub integral: f64,
    pub derivative: f64,
    /// The time over which the derivative is smoothed, in seconds.
    pub filter: f64,
    /// Without this, a sudden change of the wanted value kicks the output.
    pub is_derivative_on_measurement: bool,
    /// How many steps are predicted, and how many moves are planned.
    pub horizon: usize,
    pub moves: usize,
    pub smoothness: f64,
    pub compensator: Option<Compensator>,
    /// What a person typed, until it becomes poles and zeros.
    #[serde(skip)]
    formula: String,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            kind: Kind::Pid,
            is_discrete: false,
            sample_time: 0.05,
            method: Method::Backward,
            proportional: 20.,
            integral: 15.,
            derivative: 6.,
            filter: 0.03,
            is_derivative_on_measurement: true,
            horizon: 30,
            moves: 5,
            smoothness: 0.02,
            compensator: None,
            formula: String::new(),
        }
    }
}

/// What the actuator can do.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub lowest: Option<f64>,
    pub highest: Option<f64>,
}

impl Limits {
    pub fn clamp(&self, value: f64) -> f64 {
        let value = self.lowest.map_or(value, |lowest| value.max(lowest));
        self.highest.map_or(value, |highest| value.min(highest))
    }
}

/// What the controller is tried on.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Test {
    /// The wanted value from the start on.
    pub reference: f64,
    /// Added to the input of the plant from the middle of the time on.
    pub disturbance: f64,
    /// The usual size of the errors of the sensor.
    pub noise: f64,
    /// In seconds.
    pub duration: Option<f64>,
}

impl Default for Test {
    fn default() -> Self {
        Self {
            reference: 1.,
            disturbance: 2.,
            noise: 0.,
            duration: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Design {
    version: u32,
    #[serde(default)]
    pub plant: Plant,
    #[serde(default)]
    pub controller: Controller,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub test: Test,
    #[serde(default)]
    pub goals: Goals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plots: Option<Vec<String>>,
    #[serde(default)]
    sliders: Vec<Slider>,
}

#[derive(Default)]
pub struct Results {
    charts: Vec<Chart>,
    readings: [Vec<String>; 5],
    warnings: Vec<String>,
    /// Where the loop has a gain of one, in rad/s.
    crossover: Option<f64>,
}

/// A way out of the studio, with the reason if this controller cannot take it.
#[derive(Serialize)]
struct Export {
    id: &'static str,
    name: &'static str,
    problem: Option<String>,
}

/// Something in a plot that a person moved.
#[derive(Deserialize)]
struct Drag {
    chart: String,
    handle: String,
    to: [f64; 2],
}

/// A value that only the export needs.
#[derive(Serialize)]
pub struct ExportOption {
    pub id: &'static str,
    pub name: &'static str,
    pub text: String,
}

#[derive(Serialize)]
pub struct ExportedFile {
    pub name: String,
    pub text: String,
}

/// What an export creates, and what a person should know about it.
#[derive(Serialize)]
pub struct Exported {
    pub files: Vec<ExportedFile>,
    pub notes: Vec<String>,
    pub options: Vec<ExportOption>,
}

#[derive(Deserialize)]
pub struct ExportRequest {
    id: String,
    /// The name of the files, without an extension.
    name: String,
    #[serde(default)]
    options: serde_json::Map<String, Value>,
}

impl ExportRequest {
    /// A typed value above zero, or the one that the export suggests.
    pub fn option(&self, id: &str, suggested: f64) -> Result<f64> {
        match self.options.get(id).and_then(Value::as_str) {
            Some(text) => {
                let value = crate::fields::parse(text)?;
                if value > 0. {
                    Ok(value)
                } else {
                    Err("The value has to be more than zero.".into())
                }
            }
            None => Ok(suggested),
        }
    }
}

const PLANT: usize = 0;
const CONTROLLER: usize = 1;
const LIMITS: usize = 2;
const TEST: usize = 3;
const GOALS: usize = 4;
const ANY: [f64; 2] = [-1e6, 1e6];

impl Design {
    pub fn is_discrete(&self) -> bool {
        self.controller.kind == Kind::Mpc
            || self.controller.is_discrete
            || self.plant.is_sampled()
            || self.compensator().is_ok_and(|it| it.is_sampled)
    }

    /// The plant, with the time of its steps if it is given in z.
    pub fn transfer(&self) -> Transfer {
        let mut transfer = self.plant.transfer();
        transfer.sample = self
            .plant
            .is_sampled()
            .then_some(self.controller.sample_time);
        transfer
    }

    pub fn compensator(&self) -> Result<&Compensator> {
        let compensator = self.controller.compensator.as_ref();
        compensator
            .filter(|_| self.controller.kind == Kind::Compensator)
            .ok_or_else(|| "The controller has no free poles and zeros.".into())
    }

    /// The poles and zeros of the controller, in z if it works in steps.
    pub fn controller_shape(&self) -> Zpk {
        let sample = self.is_discrete().then_some(self.controller.sample_time);
        match (self.compensator(), sample) {
            (Ok(compensator), Some(sample)) => compensator.stepped(sample),
            (Ok(compensator), None) => compensator.shape(),
            (Err(_), _) => pid::shape(&self.controller, sample),
        }
    }

    /// The whole loop, or nothing for a controller that is not linear or a
    /// delay that is too long.
    pub fn loop_shape(&self, plant: &Transfer) -> Option<Zpk> {
        if self.controller.kind == Kind::Mpc {
            return None;
        }
        let sample = self.is_discrete().then_some(self.controller.sample_time);
        Some(Zpk::of_plant(plant, sample)?.times(self.controller_shape()))
    }

    /// Whether every pole of the loop settles. Nothing if that is not known.
    pub fn is_closed_loop_stable(&self, plant: &Transfer) -> Option<bool> {
        let is_discrete = self.is_discrete();
        let closed = self.loop_shape(plant)?.closed();
        Some(closed.iter().all(|pole| {
            if is_discrete {
                pole.abs() < 1. - 1e-9
            } else {
                pole.re < 0.
            }
        }))
    }

    pub fn check_controller(&self) -> Result<()> {
        let controller = &self.controller;
        if controller.sample_time <= 0. || controller.filter <= 0. {
            return Err("The times have to be more than zero.".into());
        }
        if controller.moves == 0 || controller.moves > controller.horizon {
            return Err("There cannot be more moves than predicted steps.".into());
        }
        self.compensator().map_or(Ok(()), Compensator::check)
    }

    fn shows(&self, plot: &str) -> bool {
        match &self.plots {
            Some(plots) => plots.iter().any(|shown| shown == plot),
            None => plots::LAYOUTS[0].1.contains(&plot),
        }
    }

    fn drag(&mut self, drag: &Drag) -> Result<()> {
        let [across, up] = drag.to;
        if !across.is_finite() || !up.is_finite() {
            return Err("There is no such place.".into());
        }
        let is_bode = drag.chart == "gain";
        let sample = self.is_discrete().then_some(self.controller.sample_time);
        if drag.handle == "gain" {
            let plant = self.transfer();
            let shape = self
                .loop_shape(&plant)
                .ok_or("This loop has no gain to drag.")?;
            // The gain that brings the loop to this place.
            let factor = if is_bode {
                let point = match sample {
                    Some(sample) => Complex::turn(across * sample),
                    None => complex(0., across),
                };
                10_f64.powf(up / 20.) / shape.at(point).abs()
            } else {
                1. / shape.at(complex(across, up)).abs()
            };
            if !factor.is_finite() || !(1e-9..1e9).contains(&factor) {
                return Ok(());
            }
            let controller = &mut self.controller;
            if controller.kind == Kind::Compensator {
                if let Some(compensator) = &mut controller.compensator {
                    compensator.gain = tidy(compensator.gain * factor);
                }
            } else {
                for gain in [
                    &mut controller.proportional,
                    &mut controller.integral,
                    &mut controller.derivative,
                ] {
                    *gain = tidy(*gain * factor);
                }
            }
            return Ok(());
        }
        let moved = |root: Root| {
            if !is_bode {
                return Root::at(complex(across, up), root.im.is_some());
            }
            // Only the speed changes, and the damping stays.
            let at = root.upper();
            let next = match sample {
                Some(sample) => {
                    let speed = at.ln();
                    let next = speed * (across * sample / speed.abs()).into();
                    Complex::turn(next.im) * next.re.exp().into()
                }
                None => at * (across / at.abs()).into(),
            };
            if next.abs().is_finite() {
                Root::at(next, root.im.is_some())
            } else {
                root
            }
        };
        let (kind, index) = drag.handle.split_once('-').unwrap_or_default();
        let index: usize = index.parse().map_err(|_| "There is no such root.")?;
        if self.controller.kind == Kind::Pid {
            return self.drag_zero(index, moved);
        }
        let compensator = self.controller.compensator.as_mut();
        let compensator = compensator.ok_or("There is no such root.")?;
        let roots = match kind {
            "zero" => &mut compensator.zeros,
            _ => &mut compensator.poles,
        };
        let root = roots.get_mut(index).ok_or("There is no such root.")?;
        *root = moved(*root);
        Ok(())
    }

    /// Finds the gains of a PID whose zeros are where a person wants them.
    fn drag_zero(&mut self, index: usize, moved: impl Fn(Root) -> Root) -> Result<()> {
        let shape = pid::shape(&self.controller, None);
        let mut zeros = Compensator::of(&shape, false).zeros;
        let zero = zeros.get_mut(index).ok_or("There is no such root.")?;
        let before = zero.re;
        *zero = moved(*zero);
        // Zeros are numbered by their place, so one that passed another would
        // continue as the other in the middle of a drag. Closer than this, the
        // rounded gains would make a pair of them.
        if let [one, other] = zeros.as_mut_slice() {
            let (zero, still) = if index == 0 {
                (one, other.re)
            } else {
                (other, one.re)
            };
            let gap = still.abs() * 0.02;
            zero.re = if before > still {
                zero.re.max(still + gap)
            } else {
                zero.re.min(still - gap)
            };
        }
        let above: Vec<_> = linear::expanded(&linear::all(&zeros))
            .iter()
            .map(|value| value * shape.gain)
            .collect();
        let controller = &mut self.controller;
        let filter = if controller.derivative == 0. {
            0.
        } else {
            controller.filter
        };
        // The denominator is s(Ts + 1), or a part of it.
        let has_integral = controller.integral != 0.;
        let scale = if filter > 0. { filter } else { 1. };
        let mut values = above.iter().rev().map(|value| value * scale);
        let mut next = || values.next().unwrap_or_default();
        let integral = if has_integral { next() } else { 0. };
        let proportional = next() - integral * filter;
        let derivative = if filter > 0. {
            next() - proportional * filter
        } else {
            0.
        };
        controller.integral = tidy(integral);
        controller.proportional = tidy(proportional);
        controller.derivative = tidy(derivative);
        Ok(())
    }

    fn add_block(&mut self, block: Block, crossover: Option<f64>) -> Result<()> {
        let plant = self.transfer();
        let speed = crossover.unwrap_or(plant.slowest());
        let sample = self.controller.sample_time;
        // The pole of the plant that rings the most.
        let ringing = plant.speeds().into_iter().filter(|pole| pole.im > 0.);
        let damping = |pole: &Complex| -pole.re / pole.abs();
        let resonance = ringing
            .filter(|pole| damping(pole) < 0.4)
            .min_by(|a, b| damping(a).total_cmp(&damping(b)))
            .map(Complex::abs);
        let compensator = self.controller.compensator.as_mut();
        let compensator = compensator
            .filter(|_| self.controller.kind == Kind::Compensator)
            .ok_or("Choose Poles and Zeros as the controller first.")?;
        compensator.add(block, speed, resonance, sample);
        Ok(())
    }

    fn exports(&self) -> Vec<Export> {
        let export = |id, name, problem| Export { id, name, problem };
        vec![
            export("c", "Software in C", None),
            export("python", "Software in Python", None),
            export("circuit", "Electronics", circuit::problem(self)),
            export("mechanism", "Mechanical", mechanical::problem(self)),
        ]
    }

    fn export(&self, request: &ExportRequest) -> Result<Exported> {
        let problem = match request.id.as_str() {
            "circuit" => circuit::problem(self),
            "mechanism" => mechanical::problem(self),
            _ => None,
        };
        if let Some(problem) = problem {
            return Err(problem);
        }
        match request.id.as_str() {
            "c" => software::c(self, request),
            "python" => software::python(self, request),
            "circuit" => circuit::export(self, request),
            "mechanism" => mechanical::export(self, request),
            _ => Err("There is no such export.".into()),
        }
    }

    /// The largest output of the controller in the test.
    fn largest_output(&self) -> Result<f64> {
        let pace = Pace::of(self, self.shown_duration());
        let sampled = self.transfer().sampled(pace.step);
        let sample = pace.step * pace.steps_per_sample as f64;
        let mut runner = runner(self, self.limits, sample)?;
        let trace = simulate(self, &sampled, &mut runner, pace, self.test.disturbance, 0.);
        Ok(trace
            .inputs
            .iter()
            .fold(0., |most, input| most.max(input.abs())))
    }

    fn calculate(&self) -> Result<Results> {
        let plant = self.transfer();
        let duration = self.shown_duration();
        let pace = Pace::of(self, duration);
        let sampled = plant.sampled(pace.step);
        let sample = pace.step * pace.steps_per_sample as f64;
        let mut runner = runner(self, self.limits, sample)?;
        let test = &self.test;
        let trace = simulate(
            self,
            &sampled,
            &mut runner,
            pace,
            test.disturbance,
            test.noise,
        );
        let is_stable = is_stable(self, duration)?;
        let loop_waves = (self.controller.kind != Kind::Mpc).then(|| waves(self, &plant));
        let mut results = Results::default();
        results.readings[PLANT] = plant_readings(&plant);

        let is_disturbed = test.disturbance != 0.;
        let facts = facts(&trace, test.reference, is_disturbed);
        if is_stable {
            let seconds = |time: Option<f64>| {
                time.map_or("not in this time".into(), |time| with_unit(time, "s"))
            };
            let mut readings = vec![
                format!("Rise time = {}", seconds(facts.rise_time)),
                format!("Settling time = {}", seconds(facts.settling_time)),
                format!("Overshoot = {:.1}%", facts.overshoot),
                format!(
                    "Error that stays = {}",
                    rounded_error(facts.steady_error, test.reference)
                ),
                format!(
                    "Largest output of the controller = {}",
                    rounded(facts.largest_input)
                ),
            ];
            if is_disturbed {
                let away = rounded(facts.deviation);
                readings.push(format!("The disturbance pushes it {away} away"));
            }
            results.readings[TEST] = readings;
        } else {
            results
                .warnings
                .push("The loop is unstable with these values.".into());
        }
        if let Some(waves) = &loop_waves {
            results.readings[CONTROLLER] = wave_readings(waves);
            results.crossover = waves.crossover;
        }
        if let Ok(compensator) = self.compensator() {
            let variable = if compensator.is_sampled { 'z' } else { 's' };
            let [above, below] = compensator
                .polynomials()
                .map(|values| polynomial_text(&values, variable));
            results.readings[CONTROLLER].insert(0, format!("({above}) / ({below})"));
        }
        if is_stable {
            let of_waves = loop_waves
                .as_ref()
                .map(|waves| (waves.sensitivity, waves.noise_gain));
            let measured = optimise::measured(&facts, of_waves);
            results.readings[GOALS] = self.goals.readings(&measured);
        }
        self.show_plots(&plant, &trace, duration, loop_waves.as_ref(), &mut results)?;
        if self.is_discrete() && self.controller.sample_time * plant.slowest() > 1. {
            let warning = "The sample time is long compared to how fast the plant changes.";
            results.warnings.push(warning.into());
        }
        let reached = |limit: Option<f64>| limit.is_some_and(|limit| trace.inputs.contains(&limit));
        if is_stable && (reached(self.limits.lowest) || reached(self.limits.highest)) {
            let note = "The controller reaches its limits, so the plant cannot follow faster.";
            results.warnings.push(note.into());
        }
        Ok(results)
    }

    fn show_plots(
        &self,
        plant: &Transfer,
        trace: &response::Trace,
        duration: f64,
        waves: Option<&Waves>,
        results: &mut Results,
    ) -> Result<()> {
        let charts = &mut results.charts;
        if self.shows("response") {
            charts.push(plots::response(self, trace));
        }
        if self.shows("controller") {
            charts.push(plots::controller(self, trace));
        }
        if self.shows("ramp") {
            charts.push(plots::ramp(self, duration)?);
        }
        if self.shows("disturbance") {
            charts.push(plots::disturbance(self, duration)?);
        }
        let Some(waves) = waves else {
            let note = "Frequency plots and the root locus need a linear controller. Prediction has limits, so it is not.";
            results.readings[CONTROLLER].push(note.into());
            return Ok(());
        };
        let mut note = None;
        for (id, plot) in [
            (
                "locus",
                plots::locus as fn(&Self, &Transfer) -> Option<Chart>,
            ),
            ("map", plots::map),
        ] {
            if self.shows(id) {
                match plot(self, plant) {
                    Some(chart) => charts.push(chart),
                    None => {
                        note = Some("The delay is too many samples long to show the root locus.")
                    }
                }
            }
        }
        for (id, chart) in ["gain", "phase"].into_iter().zip(plots::bode(self, waves)) {
            if self.shows(id) {
                charts.push(chart);
            }
        }
        for (id, plot) in [
            ("nyquist", plots::nyquist as fn(&Self, &Waves) -> Chart),
            ("nichols", plots::nichols),
            ("sensitivity", plots::sensitivity),
        ] {
            if self.shows(id) {
                charts.push(plot(self, waves));
            }
        }
        if plant.delay > 0. && !self.is_discrete() && (self.shows("locus") || self.shows("map")) {
            note =
                Some("The root locus shows the delay as three poles and zeros that act like it.");
        }
        results.readings[CONTROLLER].extend(note.map(Into::into));
        Ok(())
    }
}

fn wave_readings(waves: &Waves) -> Vec<String> {
    let mut readings = Vec::new();
    if let Some(margin) = waves.phase_margin {
        readings.push(format!("Phase margin = {margin:.0}°"));
    }
    if let Some([factor, _]) = waves.gain_margin {
        readings.push(format!("Gain margin = {:.1} dB", 20. * factor.log10()));
    }
    if let Some(crossover) = waves.crossover {
        readings.push(format!("Bandwidth ≈ {}", with_unit(crossover, "rad/s")));
    }
    readings.push(format!(
        "Largest sensitivity = {:.2} (below 2 is robust)",
        waves.sensitivity
    ));
    readings
}

fn rounded_error(error: f64, reference: f64) -> String {
    // Less than this is only the end of the settling.
    if error.abs() < 1e-3 * reference.abs() {
        "0".into()
    } else {
        rounded(error)
    }
}

fn plant_readings(plant: &plant::Transfer) -> Vec<String> {
    let mut readings = vec![plant.text()];
    if plant.falls_over() {
        readings.push("Without control, it runs away by itself.".into());
    }
    readings
}

impl Subject for Design {
    const EXTENSION: &'static str = "control";

    type Results = Results;

    fn check(&self) -> Result<()> {
        if self.version != 1 {
            return Err("The controller was saved by a newer version of Zee.".into());
        }
        if let (Some(lowest), Some(highest)) = (self.limits.lowest, self.limits.highest)
            && lowest >= highest
        {
            return Err("The lowest output has to be below the highest one.".into());
        }
        self.check_controller()?;
        if self.test.duration.is_some_and(|duration| duration <= 0.) {
            return Err("The shown time has to be more than zero.".into());
        }
        self.plant.check()
    }

    fn section_names(&self) -> Vec<&'static str> {
        vec!["Plant", "Controller", "Limits", "Test", "Goals"]
    }

    fn fields(&mut self) -> Vec<Field<'_>> {
        let is_discrete = self.is_discrete();
        let has_steps = self.plant.is_sampled() || self.compensator().is_ok_and(|it| it.is_sampled);
        let mut fields = self.plant.fields(PLANT);
        let Controller {
            kind,
            is_discrete: samples,
            sample_time,
            method,
            proportional,
            integral,
            derivative,
            filter,
            is_derivative_on_measurement,
            horizon,
            moves,
            smoothness,
            compensator,
            formula,
        } = &mut self.controller;
        let chosen = *kind;
        let is_pid = chosen == Kind::Pid;
        let mut add = |section, row, name, kind| {
            fields.push(Field {
                section,
                row,
                name,
                kind,
            });
        };
        let number = |value, unit, allowed| FieldKind::Number {
            value,
            unit,
            allowed,
        };
        let choice = FieldKind::Choice {
            names: vec!["PID", "Prediction (MPC)", "Poles and Zeros"],
            chosen: chosen as usize,
            choose: Box::new(|index| *kind = [Kind::Pid, Kind::Mpc, Kind::Compensator][index]),
        };
        add(CONTROLLER, 0, "Controller", choice);
        // Something given in z always works in steps.
        if chosen != Kind::Mpc && !has_steps {
            let choice = FieldKind::Choice {
                names: vec!["Continuous", "Discrete"],
                chosen: usize::from(is_discrete),
                choose: Box::new(|index| *samples = index == 1),
            };
            add(CONTROLLER, 1, "Time", choice);
        }
        if is_pid {
            add(CONTROLLER, 2, "Proportional", number(proportional, "", ANY));
            add(CONTROLLER, 3, "Integral", number(integral, "/s", ANY));
            add(CONTROLLER, 4, "Derivative", number(derivative, "s", ANY));
            add(
                CONTROLLER,
                5,
                "Derivative Filter",
                number(filter, "s", [1e-9, 1e4]),
            );
            add(
                CONTROLLER,
                6,
                "Derivative of Output Only",
                FieldKind::Switch(is_derivative_on_measurement),
            );
        }
        if is_discrete {
            add(
                CONTROLLER,
                7,
                "Sample Time",
                number(sample_time, "s", [1e-7, 1e4]),
            );
        }
        if is_pid && is_discrete {
            let choice = FieldKind::Choice {
                names: vec!["Backward Difference", "Trapezoids (Tustin)"],
                chosen: usize::from(*method == Method::Trapezoid),
                choose: Box::new(|index| *method = [Method::Backward, Method::Trapezoid][index]),
            };
            add(CONTROLLER, 8, "Method", choice);
        }
        if chosen == Kind::Mpc {
            let whole = |value, allowed| FieldKind::Whole { value, allowed };
            add(CONTROLLER, 9, "Predicted Steps", whole(horizon, [1, 150]));
            add(CONTROLLER, 10, "Planned Moves", whole(moves, [1, 12]));
            add(
                CONTROLLER,
                11,
                "Smoothness",
                number(smoothness, "", [1e-6, 1e3]),
            );
        }
        if let Some(compensator) = compensator.as_mut().filter(|_| chosen == Kind::Compensator) {
            let typed = FieldKind::Typed {
                text: "Type one…".into(),
                set: Box::new(|text| {
                    formula::read(text)?;
                    *formula = text.into();
                    Ok(())
                }),
            };
            add(CONTROLLER, 12, "New Formula", typed);
            let Compensator {
                gain, zeros, poles, ..
            } = compensator;
            add(CONTROLLER, 13, "Gain", number(gain, "", [-1e9, 1e9]));
            for (row, name, roots) in [(14, "Zeros", zeros), (15, "Poles", poles)] {
                add(CONTROLLER, row, name, roots_field(0, 0, name, roots).kind);
            }
        }
        let optional = |value, unit, none, allowed| FieldKind::Optional {
            value,
            unit,
            allowed,
            none,
        };
        let Limits { lowest, highest } = &mut self.limits;
        add(
            LIMITS,
            0,
            "Lowest Output",
            optional(lowest, "", "No limit", ANY),
        );
        add(
            LIMITS,
            1,
            "Highest Output",
            optional(highest, "", "No limit", ANY),
        );
        let Test {
            reference,
            disturbance,
            noise,
            duration,
        } = &mut self.test;
        add(TEST, 0, "Wanted Value", number(reference, "", ANY));
        add(TEST, 1, "Disturbance", number(disturbance, "", ANY));
        add(TEST, 2, "Sensor Noise", number(noise, "", [0., 1e6]));
        add(
            TEST,
            3,
            "Shown Time",
            optional(duration, "s", "Automatic", [1e-6, 1e6]),
        );
        let Goals {
            aim,
            overshoot,
            settling_time,
            output,
            sensitivity,
            noise_gain,
            variation,
        } = &mut self.goals;
        let choice = FieldKind::Choice {
            names: vec!["Remove Disturbances", "Follow the Wanted Value", "Both"],
            chosen: *aim as usize,
            choose: Box::new(|index| *aim = [Aim::Disturbance, Aim::Following, Aim::Both][index]),
        };
        add(GOALS, 0, "Aim", choice);
        for (row, name, value, unit, allowed) in [
            (1, "Most Overshoot", overshoot, "%", [0., 200.]),
            (2, "Longest Settling", settling_time, "s", [1e-6, 1e6]),
            (3, "Largest Output", output, "", [1e-6, 1e9]),
            (4, "Largest Sensitivity", sensitivity, "", [1.05, 10.]),
            (5, "Largest Noise Gain", noise_gain, "", [1e-6, 1e9]),
        ] {
            add(GOALS, row, name, optional(value, unit, "No limit", allowed));
        }
        add(
            GOALS,
            6,
            "Plant Varies by",
            number(variation, "%", [0., 60.]),
        );
        fields
    }

    fn sliders(&mut self) -> &mut Vec<Slider> {
        &mut self.sliders
    }

    fn solve(&self, _: Option<Results>) -> Results {
        self.calculate().unwrap_or_else(|error| Results {
            warnings: vec![error],
            ..Default::default()
        })
    }

    fn charts(results: &Results) -> Vec<Chart> {
        results.charts.clone()
    }

    fn readings(results: &Results, section: usize) -> Vec<String> {
        results.readings.get(section).cloned().unwrap_or_default()
    }

    fn warnings(results: &Results) -> Vec<String> {
        results.warnings.clone()
    }

    fn picture(&self, _: &mut Results, _: &Moment) -> Value {
        let blocks: &[_] = if self.controller.kind == Kind::Compensator {
            &BLOCKS
        } else {
            &[]
        };
        json!({ "exports": self.exports(), "blocks": blocks })
    }

    fn plots() -> Plots {
        Plots {
            all: plots::PLOTS,
            layouts: plots::LAYOUTS,
        }
    }

    fn shown_plots(&mut self) -> &mut Option<Vec<String>> {
        &mut self.plots
    }

    fn settle(&mut self) -> Result<()> {
        let sample = self.is_discrete().then_some(self.controller.sample_time);
        let formula = std::mem::take(&mut self.controller.formula);
        if !formula.is_empty() {
            let formula::Formula { value, is_sampled } = formula::read(&formula)?;
            if value.numerator.iter().all(|value| *value == 0.) {
                return Err("A controller of zero does nothing.".into());
            }
            let shape = Zpk::of(&value.numerator, &value.denominator);
            self.controller.compensator = Some(Compensator::of(&shape, is_sampled));
        } else if self.controller.kind == Kind::Compensator && self.controller.compensator.is_none()
        {
            // The PID so far is a better start than nothing.
            let shape = pid::shape(&self.controller, sample);
            self.controller.compensator = Some(Compensator::of(&shape, sample.is_some()));
        }
        Ok(())
    }

    fn acts() -> &'static [&'static str] {
        &["tune", "drag", "add_block", "use_controller"]
    }

    fn act(&mut self, results: &Results, method: &str, params: Value) -> Result<()> {
        #[derive(Deserialize)]
        struct Tune {
            style: Style,
        }
        #[derive(Deserialize)]
        struct Add {
            id: Block,
        }
        #[derive(Deserialize)]
        struct Use {
            controller: Controller,
        }
        match method {
            "tune" => tune::tune(self, read::<Tune>(params)?.style),
            "drag" => self.drag(&read(params)?),
            "add_block" => self.add_block(read::<Add>(params)?.id, results.crossover),
            _ => {
                self.controller = read::<Use>(params)?.controller;
                self.test.duration = None;
                Ok(())
            }
        }
    }

    fn ask(&self, _: &Results, method: &str, params: Value) -> Result<Value> {
        match method {
            "export" => crate::write(self.export(&read(params)?)?),
            "optimise" => optimise::optimise(self),
            _ => Err(format!("There is no command named {method}.")),
        }
    }
}
