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
    let sampled = design.transfer().sampled(pace.step);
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
    let found = waves(&design, &design.transfer());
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
                let slowest = design.transfer().slowest();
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
    let plant = design.transfer();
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
    let compensator = json!({
        "gain": 60.0,
        "zeros": [{ "re": -1.0, "im": 1.5 }],
        "poles": [{ "re": 0.0 }, { "re": -20.0 }, { "re": -30.0 }],
    });
    designs.push(design(
        json!({}),
        json!({ "kind": "compensator", "is_discrete": true, "compensator": compensator }),
    ));
    let compensator = json!({
        "gain": 8.0,
        "zeros": [{ "re": 0.95 }],
        "poles": [{ "re": 0.3 }],
        "is_sampled": true,
    });
    designs.push(design(
        json!({}),
        json!({ "kind": "compensator", "compensator": compensator }),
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

fn changed(design: &Design, method: &str, params: Value) -> Design {
    let mut changed = design.clone();
    let results = design.solve(None);
    changed.act(&results, method, params).unwrap();
    changed.settle().unwrap();
    changed.check().unwrap();
    changed
}

fn with_formula(design: &Design, formula: &str) -> Design {
    let mut changed = design.clone();
    changed.controller.kind = Kind::Compensator;
    changed.controller.formula = formula.into();
    changed.settle().unwrap();
    changed.check().unwrap();
    changed
}

fn plant_formula(formula: &str) -> Value {
    json!({ "kind": "formula", "formula": formula })
}

fn is_near(one: &Trace, other: &Trace, room: f64) {
    assert_eq!(one.outputs.len(), other.outputs.len());
    for (step, (a, b)) in one.outputs.iter().zip(&other.outputs).enumerate() {
        assert!((a - b).abs() < room, "step {step}: {a} {b}");
    }
}

#[test]
fn test_all_ways_to_describe_a_loop_agree() {
    let usual = design(
        json!({ "kind": "mass" }),
        json!({ "is_derivative_on_measurement": false }),
    );
    let formula = design(
        plant_formula("1/(s^2 + s + 5)"),
        json!({ "is_derivative_on_measurement": false }),
    );
    is_near(&run(&usual, 5.), &run(&formula, 5.), 1e-9);
    // The same PID as poles and zeros.
    let mut free = usual.clone();
    free.controller.kind = Kind::Compensator;
    free.settle().unwrap();
    is_near(&run(&usual, 5.), &run(&free, 5.), 5e-3);
    let typed = with_formula(&usual, "20 + 15/s + 6s/(0.03s+1)");
    is_near(&run(&free, 5.), &run(&typed, 5.), 1e-3);
    let (one, other) = (
        waves(&usual, &usual.transfer()),
        waves(&typed, &typed.transfer()),
    );
    assert!((one.sensitivity - other.sensitivity).abs() < 1e-3);
    assert!((one.phase_margin.unwrap() - other.phase_margin.unwrap()).abs() < 0.05);
    let blocks = design(plant_formula("feedback(1/s^2, s + 5)"), json!({}));
    let text = blocks.transfer().text();
    assert_eq!(text, "(1) / (s² + s + 5)");
}

#[test]
fn test_plants_in_z_follow_their_equation() {
    // y[k+1] = 0.9 y[k] + 0.1 u[k], with u = 2 (1 - y).
    let design = design(
        plant_formula("0.1/(z - 0.9)"),
        json!({ "proportional": 2.0, "integral": 0.0, "derivative": 0.0, "sample_time": 0.5 }),
    );
    assert!(design.is_discrete());
    let mut design = design;
    design.test.disturbance = 0.;
    let trace = run(&design, 20.);
    let mut output = 0.;
    for (step, shown) in trace.outputs.iter().enumerate() {
        assert!((output - shown).abs() < 1e-12, "{step}");
        output = 0.9 * output + 0.1 * 2. * (1. - output);
    }
    let closed = design.loop_shape(&design.transfer()).unwrap().closed();
    assert!((closed[0].re - 0.7).abs() < 1e-9);
    // The time constant is that of exp(-t/τ) = 0.9 in half a second.
    assert!((design.transfer().slowest() + 0.9_f64.ln() / 0.5).abs() < 1e-9);
    for style in [Style::Calm, Style::Balanced] {
        let mut tuned = design.clone();
        tuned.controller = Controller {
            sample_time: 0.5,
            ..Default::default()
        };
        tune(&mut tuned, style).unwrap();
        let facts = facts(&run(&tuned, tuned.shown_duration()), 1., false);
        assert!(facts.steady_error.abs() < 0.03, "{facts:?}");
    }
}

#[test]
fn test_the_root_locus_is_that_of_the_books() {
    // K / (s (s + 1) (s + 2)): the branches meet at -0.4226 and cross the
    // imaginary axis at √2 for K = 6.
    let at_gain = |gain: f64| {
        design(
            plant_formula("1/(s*(s+1)*(s+2))"),
            json!({ "proportional": gain, "integral": 0.0, "derivative": 0.0 }),
        )
    };
    let edge = at_gain(6.);
    let closed = edge.loop_shape(&edge.transfer()).unwrap().closed();
    let crossing = closed.iter().find(|pole| pole.im > 0.1).unwrap();
    assert!(crossing.re.abs() < 1e-9 && (crossing.im - 2_f64.sqrt()).abs() < 1e-9);
    assert_eq!(
        at_gain(5.9).is_closed_loop_stable(&edge.transfer()),
        Some(true)
    );
    assert_eq!(
        at_gain(6.1).is_closed_loop_stable(&edge.transfer()),
        Some(false)
    );

    let chart = super::plots::locus(&at_gain(1.), &edge.transfer()).unwrap();
    let branches: Vec<_> = chart
        .lines
        .iter()
        .filter(|line| matches!(line.tone, crate::chart::Tone::Main))
        .collect();
    assert_eq!(branches.len(), 3);
    let parting = branches
        .iter()
        .flat_map(|line| line.points.iter())
        .filter(|[_, im]| *im > 1e-3 && *im < 0.1)
        .map(|[re, _]| *re);
    for re in parting {
        assert!((re + 0.4226).abs() < 0.02, "{re}");
    }
    // Every point of a branch belongs to a gain above zero.
    let shape = at_gain(1.).loop_shape(&edge.transfer()).unwrap();
    for [re, im] in branches.iter().flat_map(|line| line.points.iter().skip(1)) {
        let value = shape.at(crate::numbers::complex(*re, *im));
        let is_far = re.hypot(*im) > 20.;
        assert!(is_far || value.angle().abs() > 3.13, "{re} {im}: {value:?}");
        // Neighbours are close, so the line has no corners.
    }
    for line in branches {
        for pair in line.points.windows(2) {
            let moved = (pair[0][0] - pair[1][0]).hypot(pair[0][1] - pair[1][1]);
            assert!(moved < 0.3 || pair[1][0].hypot(pair[1][1]) > 6., "{pair:?}");
        }
    }
}

#[test]
fn test_dragging_puts_poles_where_the_mouse_is() {
    let start = design(json!({}), json!({ "integral": 0.0 }));
    let drag = |design: &Design, chart: &str, handle: &str, to: [f64; 2]| {
        changed(
            design,
            "drag",
            json!({ "chart": chart, "handle": handle, "to": to }),
        )
    };
    // A point of the branch: the closed loop then has a pole there.
    let shape = start.loop_shape(&start.transfer()).unwrap();
    let target = shape.closed_from(2., &shape.closed())[0];
    let moved = drag(&start, "locus", "gain", [target.re, target.im]);
    assert!((moved.controller.proportional - 40.).abs() < 0.01);
    assert!((moved.controller.derivative - 12.).abs() < 0.01);
    // The curve of the gain follows the mouse.
    let moved = drag(&start, "gain", "gain", [10., 6.]);
    let waves = waves(&moved, &moved.transfer());
    let after = waves.frequencies.iter().position(|at| *at >= 10.).unwrap();
    assert!((20. * waves.sizes[after].log10() - 6.).abs() < 0.2);

    // The zeros of a PID, with all three gains and with only two.
    for (controller, count) in [
        (json!({}), 2),
        (json!({ "integral": 0.0 }), 1),
        (json!({ "derivative": 0.0 }), 1),
    ] {
        let start = design(json!({}), controller);
        let roots = start.movable_roots();
        let found: usize = roots.iter().map(|(_, root, _)| root.both().count()).sum();
        assert_eq!(found, count);
        let to = [-2.5, 1.];
        let last = roots
            .iter()
            .position(|(_, root, _)| roots.iter().all(|(_, other, _)| root.re <= other.re));
        let last = last.unwrap();
        let moved = drag(&start, "locus", &roots[last].0, to);
        let zero = moved.movable_roots()[last].1;
        assert!((zero.re + 2.5).abs() < 1e-3, "{zero:?}");
        if count == 2 {
            // It stops at the other one instead of trading places with it.
            let other = roots[1 - last].1.re;
            let moved = drag(&start, "locus", &roots[last].0, [other + 1., 0.]);
            let now = moved.movable_roots();
            assert!((now[1 - last].1.re - other).abs() < 1e-3, "{now:?}");
            assert!(
                now[last].1.re < other && now[last].1.re > other * 1.03,
                "{now:?}"
            );
        }
        assert_eq!(
            moved.controller.integral == 0.,
            start.controller.integral == 0.
        );
    }

    let free = with_formula(&start, "10*(s+2)/(s+30)");
    let moved = drag(&free, "locus", "pole-0", [-50., 3.]);
    assert_eq!(moved.compensator().unwrap().poles[0].re, -50.);
    let moved = drag(&free, "gain", "zero-0", [4., 0.]);
    assert_eq!(moved.compensator().unwrap().zeros[0].re, -4.);
    let in_z = with_formula(&start, "10*(z-0.9)/(z-0.2)");
    assert!(in_z.is_discrete());
    let moved = drag(&in_z, "locus", "zero-0", [0.8, 0.]);
    assert_eq!(moved.compensator().unwrap().zeros[0].re, 0.8);
}

#[test]
fn test_blocks_do_what_they_are_for() {
    let start = with_formula(&design(json!({ "stiffness": 0.0 }), json!({})), "4");
    let margin = |design: &Design| {
        let waves = waves(design, &design.transfer());
        (waves.crossover.unwrap(), waves.phase_margin.unwrap())
    };
    let (speed, phase) = margin(&start);
    let lead = changed(&start, "add_block", json!({ "id": "lead" }));
    let (same, more) = margin(&lead);
    assert!((same / speed - 1.).abs() < 0.02 && more > phase + 45.);
    let integral = changed(&lead, "add_block", json!({ "id": "integral" }));
    // The slow part of the integral takes a while to make up for the push.
    let trace = run(&integral, integral.shown_duration() * 4.);
    assert!((trace.outputs.last().unwrap() - 1.).abs() < 0.002);
    for id in ["lag", "notch", "low_pass"] {
        let added = changed(&lead, "add_block", json!({ "id": id }));
        assert!((margin(&added).0 / speed - 1.).abs() < 0.05, "{id}");
    }
    let ringing = design(
        json!({ "kind": "second_order", "frequency": 7.0, "damping_ratio": 0.02 }),
        json!({}),
    );
    let notch = changed(
        &with_formula(&ringing, "1"),
        "add_block",
        json!({ "id": "notch" }),
    );
    let zero = notch.compensator().unwrap().zeros[0].upper().abs();
    assert!((zero - 7.).abs() < 0.01);
}

#[test]
fn test_every_plot_works_for_every_loop() {
    let all: Vec<_> = super::plots::PLOTS.iter().map(|(id, _)| *id).collect();
    let mut loops: Vec<_> = plants()
        .into_iter()
        .map(|(name, plant)| (name, plant, json!({})))
        .collect();
    loops.push(("in z", plant_formula("0.1/(z-0.9)"), json!({})));
    loops.push((
        "late steps",
        json!({ "delay": 0.2 }),
        json!({ "is_discrete": true }),
    ));
    loops.push(("prediction", json!({}), json!({ "kind": "mpc" })));
    loops.push((
        "free",
        json!({}),
        json!({ "kind": "compensator", "compensator": { "gain": 3.0 } }),
    ));
    for (name, plant, controller) in loops {
        let mut design = design(plant, controller);
        design.plots = Some(all.iter().map(|id| (*id).into()).collect());
        design.goals.settling_time = Some(1.);
        let started = std::time::Instant::now();
        let results = design.solve(None);
        let elapsed = started.elapsed();
        let expected = if name == "prediction" { 4 } else { all.len() };
        assert_eq!(
            results.charts.len(),
            expected,
            "{name}: {:?}",
            results.warnings
        );
        for chart in &results.charts {
            let ends = [
                chart.across.lowest,
                chart.across.highest,
                chart.up.lowest,
                chart.up.highest,
            ];
            assert!(
                ends.iter().all(|end| end.is_finite()),
                "{name}, {}",
                chart.id
            );
            assert!(
                ends[0] < ends[1] && ends[2] < ends[3],
                "{name}, {}: {ends:?}",
                chart.id
            );
            // Numbers that are not finite would become null.
            let text = serde_json::to_string(chart).unwrap();
            assert!(!text.contains("null"), "{name}, {}", chart.id);
        }
        println!("PLOTS {name} {elapsed:?}");
    }
}

#[test]
fn test_optimising_keeps_the_limits() {
    for (name, plant) in plants() {
        let mut design = design(plant, json!({}));
        design.test.disturbance = 0.;
        let mut tuned = design.clone();
        tune(&mut tuned, Style::Balanced).unwrap();
        design.controller = tuned.controller;
        if name == "pendulum" {
            // Catching something that falls always overshoots.
            design.goals.overshoot = None;
            design.goals.sensitivity = Some(2.5);
        }
        let started = std::time::Instant::now();
        let found =
            super::optimise::optimise(&design).unwrap_or_else(|error| panic!("{name}: {error}"));
        println!(
            "OPTIMISE {name} {:?} {} {}",
            started.elapsed(),
            found["rows"][4],
            found["notes"]
        );
        assert!(started.elapsed().as_secs() < 12);
        let after = changed(
            &design,
            "use_controller",
            json!({ "controller": found["controller"] }),
        );
        assert!(is_stable(&after, after.shown_duration()).unwrap(), "{name}");
        let limit = design.goals.sensitivity.unwrap();
        for gain in [0.9, 1.1] {
            let sensitivity = waves(&after, &after.transfer().varied(gain, 1.)).sensitivity;
            assert!(sensitivity < limit * 1.03, "{name}: {sensitivity}");
        }
        let error = found["rows"][4]["before"].as_str().unwrap();
        assert!(
            error == "–" || error.trim_end_matches('%').parse::<f64>().unwrap() > 85.,
            "{name}: {error}"
        );
    }
}

#[test]
fn test_optimising_works_for_every_kind_and_says_what_stops_it() {
    let mut design = design(json!({}), json!({}));
    design.goals.output = Some(30.);
    let found = super::optimise::optimise(&design).unwrap();
    let notes = found["notes"].to_string();
    assert!(notes.contains("What stops it"), "{notes}");
    let after = changed(
        &design,
        "use_controller",
        json!({ "controller": found["controller"] }),
    );
    assert!(facts(&run(&after, after.shown_duration()), 1., true).largest_input < 30.5);

    design.goals.output = None;
    design.controller.integral = 0.;
    let found = super::optimise::optimise(&design).unwrap();
    assert_eq!(found["controller"]["integral"], 0.);

    let free = with_formula(&design, "5*(s+1)*(s+3)/(s*(s+40))");
    let found = super::optimise::optimise(&free).unwrap();
    assert_eq!(found["controller"]["compensator"]["poles"][0]["re"], 0.);
    let before = found["rows"][3]["before"].as_str().unwrap();
    assert!(
        before.trim_end_matches('%').parse::<f64>().unwrap() > 110.,
        "{found}"
    );

    let in_z = with_formula(&design, "10*(z-0.9)/(z-0.2)");
    super::optimise::optimise(&in_z).unwrap();
    design.controller.kind = Kind::Mpc;
    design.controller.sample_time = 0.1;
    let started = std::time::Instant::now();
    super::optimise::optimise(&design).unwrap();
    println!("OPTIMISE mpc {:?}", started.elapsed());

    design.controller.kind = Kind::Pid;
    design.goals.settling_time = Some(1e-3);
    let found = super::optimise::optimise(&design).unwrap();
    assert!(
        found["notes"]
            .to_string()
            .contains("No controller was found that keeps")
    );
}
