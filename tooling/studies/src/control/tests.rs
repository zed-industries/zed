use std::{fs, process::Command};

use serde_json::{Value, json};

use super::{
    Controller, Design, ExportRequest, Kind, Limits, Method,
    mpc::{Model, Mpc},
    plant::{Plant, PlantKind},
    response::{Pace, Trace, facts, is_stable, runner, simulate, waves},
    tune::{Style, tune},
};
use crate::document::Subject as _;

fn design(plant: Value, controller: Value) -> Design {
    let design = json!({ "version": 1, "plant": plant, "controller": controller });
    let design: Design = serde_json::from_value(design).unwrap();
    design.check().unwrap();
    design
}

fn run(design: &Design, duration: f64) -> Trace {
    let pace = Pace::of(design, duration);
    let sampled = design.plant.transfer().sampled(pace.step);
    let sample = pace.step * pace.steps_per_sample as f64;
    let mut runner = runner(design, design.limits, sample).unwrap();
    let test = &design.test;
    simulate(
        design,
        &sampled,
        &mut runner,
        pace,
        test.disturbance,
        test.noise,
    )
}

#[test]
fn test_a_loop_follows_the_exact_solution() {
    // The integral cancels the pole of the plant, so that 1 - exp(-2t) is left.
    let mut design = design(
        json!({ "kind": "first_order", "gain": 1.0, "time_constant": 1.0 }),
        json!({ "proportional": 2.0, "integral": 2.0, "derivative": 0.0 }),
    );
    design.test.disturbance = 0.;
    let trace = run(&design, 5.);
    for (time, output) in trace.times.iter().zip(&trace.outputs) {
        assert!(
            (output - (1. - (-2. * time).exp())).abs() < 2e-3,
            "{time}: {output}"
        );
    }
    let facts = facts(&trace, 1., false);
    assert!((facts.rise_time.unwrap() - 9_f64.ln() / 2.).abs() < 5e-3);
    assert!((facts.settling_time.unwrap() - 50_f64.ln() / 2.).abs() < 0.02);
    assert!(facts.overshoot < 0.1);
}

#[test]
fn test_sampling_a_plant_changes_nothing() {
    // A second order system without damping is a cosine.
    let plant = Plant {
        kind: PlantKind::SecondOrder,
        gain: 3.,
        frequency: 200.,
        damping_ratio: 0.,
        ..Default::default()
    };
    let transfer = plant.transfer();
    let sampled = transfer.sampled(1e-3);
    let mut state = vec![0.; 2];
    for step in 0..500 {
        let output = crate::numbers::dot(&sampled.c, &state);
        let exact = 3. * (1. - (200. * f64::from(step) * 1e-3).cos());
        assert!((output - exact).abs() < 1e-8, "{step}: {output} {exact}");
        sampled.step(&mut state, 1.);
    }
    // Slow waves see no steps.
    let (one, other) = (transfer.at(1.), transfer.sampled(1e-5).at(1.).unwrap());
    assert!((one - other).abs() < 1e-4);
}

#[test]
fn test_margins_are_those_of_the_books() {
    // 1 / (s (s + 1) (s/2 + 1)) has a gain margin of 3 at the root of 2.
    let design = design(
        json!({ "kind": "transfer_function", "numerator": [1.0], "denominator": [0.5, 1.5, 1.0, 0.0] }),
        json!({ "proportional": 1.0, "integral": 0.0, "derivative": 0.0 }),
    );
    let found = waves(&design, &design.plant.transfer());
    let [factor, frequency] = found.gain_margin.unwrap();
    assert!((factor - 3.).abs() < 0.01 && (frequency - 2_f64.sqrt()).abs() < 0.01);
    let crossover = found.crossover.unwrap();
    let phase = -90. - crossover.atan().to_degrees() - (crossover / 2.).atan().to_degrees();
    assert!((found.phase_margin.unwrap() - 180. - phase).abs() < 0.1);
    for (gain, is_expected) in [(2.85, true), (3.1, false)] {
        let mut design = design.clone();
        design.controller.proportional = gain;
        assert_eq!(is_stable(&design, 60.).unwrap(), is_expected, "{gain}");
    }
}

fn plants() -> Vec<(&'static str, Value)> {
    vec![
        (
            "first order",
            json!({ "kind": "first_order", "gain": 2.0, "time_constant": 5.0 }),
        ),
        (
            "falling gain",
            json!({ "kind": "first_order", "gain": -2.0, "time_constant": 5.0 }),
        ),
        (
            "late",
            json!({ "kind": "first_order", "gain": 1.0, "time_constant": 10.0, "delay": 4.0 }),
        ),
        ("mass", json!({ "kind": "mass" })),
        (
            "fast",
            json!({ "kind": "second_order", "frequency": 3000.0, "damping_ratio": 0.1 }),
        ),
        (
            "motor",
            json!({ "kind": "motor_position", "gain": 0.5, "time_constant": 0.02 }),
        ),
        ("pendulum", json!({ "kind": "pendulum", "damping": 0.0 })),
        (
            "third order",
            json!({ "kind": "transfer_function", "numerator": [1.0], "denominator": [1.0, 3.0, 3.0, 1.0] }),
        ),
    ]
}

#[test]
fn test_tuned_controllers_work_on_all_plants() {
    for (name, plant) in plants() {
        for style in [Style::Calm, Style::Balanced, Style::Fast] {
            for kind in ["pid", "discrete", "mpc"] {
                let mut design = design(plant.clone(), json!({}));
                let slowest = design.plant.transfer().slowest();
                design.controller.kind = if kind == "mpc" { Kind::Mpc } else { Kind::Pid };
                design.controller.is_discrete = kind == "discrete";
                design.controller.sample_time = 0.02 / slowest;
                design.test.disturbance = 0.;
                let about = format!("{name}, {style:?}, {kind}");
                tune(&mut design, style).unwrap_or_else(|error| panic!("{about}: {error}"));
                let duration = design.shown_duration();
                assert!(is_stable(&design, duration).unwrap(), "{about}");
                let facts = facts(&run(&design, duration), 1., false);
                let settling = facts.settling_time;
                assert!(facts.steady_error.abs() < 0.03, "{about}: {facts:?}");
                assert!(settling.is_some(), "{about}: {facts:?}");
                let allowed = if name == "pendulum" { 90. } else { 50. };
                assert!(facts.overshoot < allowed, "{about}: {facts:?}");
            }
        }
    }
}

#[test]
fn test_limits_hold_and_the_integral_does_not_wind_up() {
    for kind in [Kind::Pid, Kind::Mpc] {
        let mut design = design(
            json!({ "kind": "first_order", "time_constant": 1.0 }),
            json!({}),
        );
        design.controller.kind = kind;
        design.limits = Limits {
            lowest: Some(0.),
            highest: Some(1.2),
        };
        design.test.disturbance = -0.1;
        tune(&mut design, Style::Fast).unwrap();
        let trace = run(&design, 12.);
        assert!(trace.inputs.iter().all(|input| (0. ..=1.2).contains(input)));
        assert!(
            trace.inputs.contains(&1.2),
            "{kind:?} does not use its limit"
        );
        let facts = facts(&trace, 1., true);
        assert!(facts.overshoot < 8., "{kind:?}: {facts:?}");
        assert!(
            (trace.outputs.last().unwrap() - 1.).abs() < 0.01,
            "{kind:?}"
        );
    }
}

#[test]
fn test_the_moves_of_a_prediction_are_the_best_ones() {
    let mut design = design(
        json!({ "kind": "mass" }),
        json!({ "kind": "mpc", "sample_time": 0.1 }),
    );
    design.limits.highest = Some(8.);
    let plant = design.plant.transfer();
    let model = Model::new(&plant, &design.controller, design.limits, 0.01).unwrap();
    let mut mpc = Mpc::new(model.clone());
    mpc.step(1., 0.);
    // No move can be better: the cost only falls towards the limit.
    let start = mpc.moves().to_vec();
    let slopes = (0..start.len()).map(|index| {
        crate::numbers::dot(model.curvature.row(index), &start) + model.for_reference[index]
    });
    let size = model.for_reference[0].abs();
    for (index, slope) in slopes.enumerate() {
        let is_at_limit = start[index] == 8.;
        assert!(
            slope.abs() < 1e-3 * size || (is_at_limit && slope < 0.),
            "{index}: {slope}"
        );
    }
    design.controller.horizon = 3;
    assert!(Model::new(&plant, &design.controller, design.limits, 0.01).is_err());
}

fn request(id: &str) -> ExportRequest {
    serde_json::from_value(json!({ "id": id, "name": "My loop" })).unwrap()
}

fn exported_values(command: &mut Command) -> Vec<f64> {
    // A test has nothing else to do while it waits.
    #[allow(clippy::disallowed_methods)]
    let output = command.output().unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && errors.is_empty(), "{errors}");
    let text = String::from_utf8(output.stdout).unwrap();
    text.lines().map(|line| line.parse().unwrap()).collect()
}

#[test]
fn test_exported_code_does_the_same_as_the_simulation() {
    let mut designs = Vec::new();
    for method in [Method::Backward, Method::Trapezoid] {
        for is_on_measurement in [true, false] {
            let mut design = design(json!({}), json!({ "is_discrete": true }));
            design.controller.method = method;
            design.controller.is_derivative_on_measurement = is_on_measurement;
            designs.push(design);
        }
    }
    designs.push(design(
        json!({ "delay": 0.2 }),
        json!({ "kind": "mpc", "sample_time": 0.1 }),
    ));
    for (index, mut design) in designs.into_iter().enumerate() {
        design.limits.highest = Some(12.);
        design.test.noise = 0.01;
        let trace = run(&design, 8.);
        let samples = &trace.samples;
        assert!(samples.len() > 50);
        let folder = tempfile::tempdir().unwrap();
        let list: Vec<_> = samples
            .iter()
            .map(|[measured, _]| format!("{measured:?}"))
            .collect();
        let list = list.join(", ");
        for language in ["c", "python"] {
            let exported = design.export(&request(language)).unwrap();
            for file in &exported.files {
                fs::write(folder.path().join(&file.name), &file.text).unwrap();
            }
            let values = if language == "c" {
                let program = folder.path().join("try.c");
                let text = format!(
                    "#include \"my_loop.h\"\n#include <stdio.h>\nint main(void) {{\n\
                     double values[] = {{{list}}};\nmy_loop_state state;\nmy_loop_start(&state);\n\
                     for (int i = 0; i < {}; i++) printf(\"%.17g\\n\", my_loop_step(&state, 1.0, values[i]));\n}}\n",
                    samples.len()
                );
                fs::write(&program, text).unwrap();
                let executable = folder.path().join("try");
                exported_values(
                    Command::new("cc")
                        .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-lm", "-o"])
                        .arg(&executable)
                        .arg(&program)
                        .arg(folder.path().join("my_loop.c")),
                );
                exported_values(&mut Command::new(executable))
            } else {
                let text = format!(
                    "import my_loop\ncontroller = my_loop.Controller()\nfor value in [{list}]:\n    print(repr(controller.step(1.0, value)))\n"
                );
                let program = folder.path().join("try.py");
                fs::write(&program, text).unwrap();
                exported_values(Command::new("python3").arg("-B").arg(program))
            };
            assert_eq!(values.len(), samples.len());
            for (step, ([_, wanted], value)) in samples.iter().zip(values).enumerate() {
                assert!(
                    (wanted - value).abs() < 1e-9 * wanted.abs().max(1.),
                    "design {index}, {language}, step {step}: {wanted} {value}"
                );
            }
        }
    }
}

#[test]
fn test_exports_say_why_they_are_impossible() {
    let is_possible = |design: &Design| {
        let exports = design.exports();
        let possible = exports.iter().map(|export| export.problem.is_none());
        possible.collect::<Vec<_>>()
    };
    let design_of = |controller: Value| design(json!({}), controller);
    let continuous = design_of(json!({}));
    assert_eq!(is_possible(&continuous), [true, true, true, false]);
    let spring = design_of(json!({ "integral": 0.0 }));
    assert_eq!(is_possible(&spring), [true; 4]);
    for controller in [
        json!({ "is_discrete": true, "integral": 0.0 }),
        json!({ "kind": "mpc" }),
    ] {
        let design = design_of(controller);
        assert_eq!(is_possible(&design), [true, true, false, false]);
        assert!(design.export(&request("circuit")).is_err());
        assert!(design.export(&request("mechanism")).is_err());
    }
    let mut motor = spring;
    motor.plant.kind = PlantKind::MotorPosition;
    assert_eq!(is_possible(&motor), [true, true, true, false]);
}

#[test]
fn test_a_continuous_controller_gets_a_sample_time_for_software() {
    let design = design(json!({}), json!({}));
    let exported = design.export(&request("c")).unwrap();
    assert_eq!(exported.options.len(), 1);
    let mut slow: ExportRequest = request("c");
    slow.options.insert("sample_time".into(), json!("0.5 s"));
    let slow = design.export(&slow).unwrap();
    assert!(
        slow.notes.iter().any(|note| note.contains("unstable")),
        "{:?}",
        slow.notes
    );
    assert!(slow.files[0].text.contains("SAMPLE_TIME 0.5"));
}

#[test]
fn test_common_parts_are_close_to_the_gains() {
    for (proportional, integral, derivative, filter) in [
        (20., 15., 6., 0.03),
        (0.02, 0.5, 0.001, 1e-4),
        (3., 2000., 1e-3, 1e-5),
    ] {
        let controller = Controller {
            proportional,
            integral,
            derivative,
            filter,
            ..Default::default()
        };
        let mut design = design(json!({}), json!({}));
        design.controller = controller;
        let mut request = request("circuit");
        request.options.insert("actuator".into(), json!("1"));
        let exported = design.export(&request).unwrap();
        for note in &exported.notes[..3] {
            let (_, percent) = note.rsplit_once('(').unwrap();
            let percent: f64 = percent.trim_end_matches("%).").parse().unwrap();
            assert!(percent.abs() < 6., "{note}");
        }
    }
}
