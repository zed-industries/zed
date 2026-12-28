//! Designs controllers: PID and prediction (MPC), in continuous and in
//! discrete time.

mod circuit;
mod mechanical;
mod mpc;
mod pid;
mod plant;
mod response;
mod software;
#[cfg(test)]
mod tests;
mod tune;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Result,
    chart::{Chart, Line, Tone},
    document::Subject,
    fields::{Field, Kind as FieldKind, Slider, rounded, with_unit},
    read,
};
use plant::Plant;
use response::{Pace, Waves, facts, is_stable, runner, simulate, waves};
use tune::Style;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Pid,
    Mpc,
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
    sliders: Vec<Slider>,
}

#[derive(Default)]
pub struct Results {
    charts: Vec<Chart>,
    readings: [Vec<String>; 4],
    warnings: Vec<String>,
}

/// A way out of the studio, with the reason if this controller cannot take it.
#[derive(Serialize)]
struct Export {
    id: &'static str,
    name: &'static str,
    problem: Option<String>,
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
const ANY: [f64; 2] = [-1e6, 1e6];

impl Design {
    pub fn is_discrete(&self) -> bool {
        self.controller.kind == Kind::Mpc || self.controller.is_discrete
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
        let sampled = self.plant.transfer().sampled(pace.step);
        let sample = pace.step * pace.steps_per_sample as f64;
        let mut runner = runner(self, self.limits, sample)?;
        let trace = simulate(self, &sampled, &mut runner, pace, self.test.disturbance, 0.);
        Ok(trace
            .inputs
            .iter()
            .fold(0., |most, input| most.max(input.abs())))
    }

    fn calculate(&self) -> Result<Results> {
        let plant = self.plant.transfer();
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
        let loop_waves = (self.controller.kind == Kind::Pid).then(|| waves(self, &plant));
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
        let points = |values: &[f64]| {
            let pairs = trace.times.iter().zip(values);
            pairs
                .map(|(time, value)| [*time, *value])
                .collect::<Vec<_>>()
        };
        let end = trace.times.last().copied().unwrap_or(duration);
        let level = |value: f64| vec![[0., value], [end, value]];
        let across = ("Time", "s");
        results.charts.push(Chart::new(
            "Response",
            across,
            ("Output of the plant", ""),
            vec![
                Line::new("Wanted", Tone::Muted, level(test.reference)),
                Line::new("Output", Tone::Main, points(&trace.outputs)),
            ],
        ));
        let mut lines = vec![Line::new("Controller", Tone::Second, points(&trace.inputs))];
        for (name, limit) in [
            ("Lowest", self.limits.lowest),
            ("Highest", self.limits.highest),
        ] {
            lines.extend(limit.map(|limit| Line::new(name, Tone::Limit, level(limit))));
        }
        let title = "Controller";
        results.charts.push(Chart::new(
            title,
            across,
            ("Output of the controller", ""),
            lines,
        ));
        if let Some(waves) = loop_waves {
            self.show_waves(&waves, &mut results);
        }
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

    fn show_waves(&self, waves: &Waves, results: &mut Results) {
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
        results.readings[CONTROLLER] = readings;
        let points = |values: Vec<f64>| {
            let pairs = waves.frequencies.iter().zip(values);
            pairs.map(|(at, value)| [*at, value]).collect::<Vec<_>>()
        };
        let sizes = waves.sizes.iter().map(|size| 20. * size.max(1e-12).log10());
        let across = ("Frequency", "rad/s");
        let ends = [
            waves.frequencies[0],
            waves.frequencies[waves.frequencies.len() - 1],
        ];
        let level = |value: f64| ends.map(|end| [end, value]).to_vec();
        let mut size = Chart::new(
            "Loop Gain",
            across,
            ("Gain", "dB"),
            vec![
                Line::new("One", Tone::Muted, level(0.)),
                Line::new("Gain", Tone::Main, points(sizes.collect())),
            ],
        )
        .logarithmic()
        .between(-80., 80.);
        let mut phase = Chart::new(
            "Loop Phase",
            across,
            ("Phase", "°"),
            vec![
                Line::new("−180°", Tone::Muted, level(-180.)),
                Line::new("Phase", Tone::Second, points(waves.phases.clone())),
            ],
        )
        .logarithmic()
        .between(-360., 90.);
        if let Some((crossover, margin)) = waves.crossover.zip(waves.phase_margin) {
            size = size.mark("", [crossover, 0.]);
            phase = phase.mark(format!("{margin:.0}°"), [crossover, margin - 180.]);
        }
        if let Some([factor, frequency]) = waves.gain_margin {
            let decibel = -20. * factor.log10();
            size = size.mark(format!("{:.1} dB", -decibel), [frequency, decibel]);
        }
        results.charts.extend([size, phase]);
    }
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
        let controller = &self.controller;
        if controller.sample_time <= 0. || controller.filter <= 0. {
            return Err("The times have to be more than zero.".into());
        }
        if controller.moves == 0 || controller.moves > controller.horizon {
            return Err("There cannot be more moves than predicted steps.".into());
        }
        if self.test.duration.is_some_and(|duration| duration <= 0.) {
            return Err("The shown time has to be more than zero.".into());
        }
        self.plant.check()
    }

    fn section_names(&self) -> Vec<&'static str> {
        vec!["Plant", "Controller", "Limits", "Test"]
    }

    fn fields(&mut self) -> Vec<Field<'_>> {
        let is_discrete = self.is_discrete();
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
        } = &mut self.controller;
        let is_pid = *kind == Kind::Pid;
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
            names: vec!["PID", "Prediction (MPC)"],
            chosen: usize::from(!is_pid),
            choose: Box::new(|index| *kind = [Kind::Pid, Kind::Mpc][index]),
        };
        add(CONTROLLER, 0, "Controller", choice);
        if is_pid {
            let choice = FieldKind::Choice {
                names: vec!["Continuous", "Discrete"],
                chosen: usize::from(is_discrete),
                choose: Box::new(|index| *samples = index == 1),
            };
            add(CONTROLLER, 1, "Time", choice);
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
        if !is_pid {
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

    fn picture(&self, _: &mut Results, _: f64) -> Value {
        json!({ "exports": self.exports() })
    }

    fn acts() -> &'static [&'static str] {
        &["tune"]
    }

    fn act(&mut self, _: &Results, _: &str, params: Value) -> Result<()> {
        #[derive(Deserialize)]
        struct Tune {
            style: Style,
        }
        tune::tune(self, read::<Tune>(params)?.style)
    }

    fn ask(&self, _: &Results, method: &str, params: Value) -> Result<Value> {
        match method {
            "export" => crate::write(self.export(&read(params)?)?),
            _ => Err(format!("There is no command named {method}.")),
        }
    }
}
