//! Compares the simulation with results that are known exactly.

use std::f64::consts::{PI, TAU};

use crate::{
    design::{Design, Position, Quantity, distance},
    hinge::{Hinge, PUSHED},
    motion::{Motion, Preset, Sweep},
    simulation::{Item, RATE, Simulation},
    solver::{Drive, Grip, Rules, with_lengths},
};

const GROUND: f64 = 100.;
const CRANK: f64 = 30.;
const COUPLER: f64 = 90.;
const ROCKER: f64 = 70.;

/// The ends of the coupler, where two circles meet.
fn exact(angle: f64) -> [Position; 2] {
    let (x, y) = (CRANK * angle.cos(), CRANK * angle.sin());
    let (across, up) = (GROUND - x, -y);
    let far = across.hypot(up);
    let along = (far * far + COUPLER * COUPLER - ROCKER * ROCKER) / (2. * far);
    let side = (COUPLER * COUPLER - along * along).sqrt();
    let end = [
        x + (along * across - side * up) / far,
        y + (along * up + side * across) / far,
    ];
    [[x, y], end]
}

fn four_bar(speed: f64) -> Design {
    let [one, other] = exact(0.);
    Design::read(
        &serde_json::json!({
            "version": 1,
            "has_gravity": true,
            "joints": [
                { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed",
                  "motor": { "link": 5, "speed": speed } },
                { "id": 2, "name": "B", "at": one },
                { "id": 3, "name": "C", "at": other },
                { "id": 4, "name": "D", "at": [GROUND, 0], "ground": "fixed" },
            ],
            "links": [
                { "id": 5, "name": "Crank", "joints": [1, 2], "mass": 30 },
                { "id": 6, "name": "Coupler", "joints": [2, 3], "mass": 90 },
                { "id": 7, "name": "Rocker", "joints": [3, 4], "mass": 70 },
            ],
        })
        .to_string(),
    )
    .unwrap()
}

fn read(design: serde_json::Value) -> Design {
    Design::read(&design.to_string()).unwrap()
}

fn close(left: Position, right: Position, tolerance: f64) {
    assert!(
        distance(left, right) < tolerance,
        "{left:?} is not {right:?}"
    );
}

/// The kinetic energy and the energy of the heights, in kg·mm²/s².
fn energy(angle: f64, speed: f64) -> f64 {
    const STEP: f64 = 1e-5;
    let bars = |angle: f64| {
        let [one, other] = exact(angle);
        [
            ([0., 0.], one, 0.03),
            (one, other, 0.09),
            ([GROUND, 0.], other, 0.07),
        ]
    };
    let state = |(one, other, _): (Position, Position, f64)| {
        let middle = [(one[0] + other[0]) / 2., (one[1] + other[1]) / 2.];
        (middle, (other[1] - one[1]).atan2(other[0] - one[0]))
    };
    let (before, now, after) = (bars(angle - STEP), bars(angle), bars(angle + STEP));
    (0..3)
        .map(|bar| {
            let mass = now[bar].2;
            let length = distance(now[bar].0, now[bar].1);
            let ((one, one_turn), (other, other_turn)) = (state(before[bar]), state(after[bar]));
            let rate = speed / (2. * STEP);
            let turn = other_turn - one_turn;
            let turning = (turn - TAU * (turn / TAU).round()) * rate;
            let moving = distance(one, other) * rate;
            let inertia = mass * length * length / 12.;
            (mass * moving * moving + inertia * turning * turning) / 2.
                + mass * 9810. * state(now[bar]).0[1]
        })
        .sum()
}

#[test]
fn test_geometry_follows_a_whole_turn() {
    let design = four_bar(60.);
    let mut drive = Drive::new(&design);
    for degrees in (0..=720).step_by(15) {
        let angle = f64::from(degrees).to_radians();
        assert!(drive.turn_to(&[angle]));
        let [one, other] = exact(angle);
        close(drive.joints[1], one, 1e-7);
        close(drive.joints[2], other, 1e-7);
    }
    assert_eq!(Rules::of(&design).freedom(&drive.joints, &design), 1);
}

#[test]
fn test_geometry_passes_a_position_in_line() {
    // Both cranks of a parallelogram are in line with the coupler at 0° and
    // 180°, where it could go on as a crossed one.
    let design = read(serde_json::json!({
        "version": 1, "has_gravity": false,
        "joints": [
            { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed", "motor": { "link": 5, "speed": 60 } },
            { "id": 2, "name": "B", "at": [0, 30] },
            { "id": 3, "name": "C", "at": [80, 30] },
            { "id": 4, "name": "D", "at": [80, 0], "ground": "fixed" },
        ],
        "links": [
            { "id": 5, "name": "1", "joints": [1, 2] },
            { "id": 6, "name": "2", "joints": [2, 3] },
            { "id": 7, "name": "3", "joints": [3, 4] },
        ],
    }));
    let mut drive = Drive::new(&design);
    assert!(drive.turn_to(&[1.9 * PI]));
    let (sine, cosine) = (PI / 2. + 1.9 * PI).sin_cos();
    close(drive.joints[2], [80. + 30. * cosine, 30. * sine], 1e-6);
}

#[test]
fn test_simulation_matches_the_exact_positions_and_torque() {
    for speed in [60., 600.] {
        let design = four_bar(speed);
        let turning = speed / 60. * TAU;
        let mut simulation = Simulation::new(&design, &design.positions());
        let steps = (RATE * 2. * 60. / speed) as usize;
        let (mut worst_torque, mut largest_torque) = (0_f64, 0_f64);
        for step in 1..=steps {
            assert!(simulation.step(), "locked at step {step}");
            let angle = turning * step as f64 / RATE;
            let [one, other] = exact(angle);
            let joints = simulation.positions();
            close(joints[1], one, 0.01);
            close(joints[2], other, 0.01);
            if step > steps / 2 {
                const STEP: f64 = 1e-3;
                let halfway = angle - turning / RATE / 2.;
                let power = energy(halfway + STEP, turning) - energy(halfway - STEP, turning);
                let expected = power / (2. * STEP) / 1e6;
                let torque = simulation
                    .measure(Item::Joint(0), Quantity::Torque)
                    .unwrap();
                worst_torque = worst_torque.max((torque - expected).abs());
                largest_torque = largest_torque.max(expected.abs());
            }
        }
        let error = worst_torque / largest_torque;
        assert!(
            error < 0.02,
            "the torque is {:.1}% wrong at {speed}",
            error * 100.
        );
    }
}

#[test]
fn test_a_slider_can_be_anywhere_and_slope() {
    // The same machine, turned and moved away from the origin.
    for slope in [0_f64, 20., 90., -135.] {
        let (sine, cosine) = slope.to_radians().sin_cos();
        let placed = |[x, y]: Position| [40. + x * cosine - y * sine, 120. + x * sine + y * cosine];
        let design = read(serde_json::json!({
            "version": 1,
            "has_gravity": true,
            "joints": [
                { "id": 1, "name": "A", "at": placed([0., 0.]), "ground": "fixed",
                  "motor": { "link": 4, "speed": 60 } },
                { "id": 2, "name": "B", "at": placed([20., 0.]) },
                { "id": 3, "name": "C", "at": placed([80., 0.]),
                  "ground": { "slider": { "angle": slope } } },
            ],
            "links": [
                { "id": 4, "name": "Crank", "joints": [1, 2] },
                { "id": 5, "name": "Rod", "joints": [2, 3] },
            ],
        }));
        let mut simulation = Simulation::new(&design, &design.positions());
        for step in 1..=RATE as usize {
            assert!(simulation.step(), "locked at {slope}° after {step} steps");
            let angle = TAU * step as f64 / RATE;
            let slider = 20. * angle.cos() + (3600. - (20. * angle.sin()).powi(2)).sqrt();
            close(simulation.positions()[2], placed([slider, 0.]), 0.01);
        }
    }
}

#[test]
fn test_a_crank_moves_a_slider() {
    let design = read(serde_json::json!({
        "version": 1, "has_gravity": true,
        "joints": [
            { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed", "motor": { "link": 4, "speed": 120 } },
            { "id": 2, "name": "B", "at": [20, 0] },
            { "id": 3, "name": "C", "at": [80, 0], "ground": { "slider": { "angle": 0 } } },
        ],
        "links": [
            { "id": 4, "name": "Crank", "joints": [1, 2] },
            { "id": 5, "name": "Rod", "joints": [2, 3] },
        ],
    }));
    let mut simulation = Simulation::new(&design, &design.positions());
    for step in 1..=(RATE as usize) {
        assert!(simulation.step());
        let angle = 2. * TAU * step as f64 / RATE;
        let slider = 20. * angle.cos() + (3600. - (20. * angle.sin()).powi(2)).sqrt();
        close(simulation.positions()[2], [slider, 0.], 0.01);
    }
}

#[test]
fn test_a_weight_swings_and_a_spring_bounces_in_time() {
    // A rod of 200 mm that hangs from one end has a known period.
    let pendulum = read(serde_json::json!({
        "version": 1, "has_gravity": true,
        "joints": [
            { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed" },
            { "id": 2, "name": "B", "at": [200. * 0.02_f64.sin(), -200. * 0.02_f64.cos()] },
        ],
        "links": [{ "id": 3, "name": "Rod", "joints": [1, 2] }],
    }));
    let period = TAU * (2. * 200. / (3. * 9810_f64)).sqrt();
    let mut simulation = Simulation::new(&pendulum, &pendulum.positions());
    for _ in 0..(period * RATE).round() as usize {
        assert!(simulation.step());
    }
    close(simulation.positions()[1], pendulum.joints[1].at, 0.02);

    // 100 g on two sliders between a spring of 1 N/mm: 100 rad/s.
    let bouncing = read(serde_json::json!({
        "version": 1, "has_gravity": false,
        "joints": [
            { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed" },
            { "id": 2, "name": "B", "at": [55, 0], "ground": { "slider": { "angle": 0 } } },
            { "id": 3, "name": "C", "at": [95, 0], "ground": { "slider": { "angle": 0 } } },
        ],
        "links": [{ "id": 4, "name": "Weight", "joints": [2, 3], "mass": 100 }],
        "springs": [{ "id": 5, "name": "Spring", "joints": [1, 2],
                      "stiffness": 1, "rest_length": 50, "damping": 0 }],
    }));
    let mut simulation = Simulation::new(&bouncing, &bouncing.positions());
    let force = |simulation: &Simulation| {
        simulation
            .measure(Item::Spring(0), Quantity::Force)
            .unwrap()
    };
    assert!((force(&simulation) - 5.).abs() < 1e-9);
    for _ in 0..(PI / 100. * RATE).round() as usize {
        assert!(simulation.step());
    }
    close(simulation.positions()[1], [45., 0.], 0.02);
    assert!((force(&simulation) - 5.).abs() < 0.02);
}

#[test]
fn test_links_that_lock_are_noticed() {
    // The crank is too long to go all the way round.
    let mut design = four_bar(60.);
    let [crank, end] = {
        let mut drive = Drive::new(&design);
        assert!(drive.turn_to(&[1.]));
        [drive.joints[1], drive.joints[2]]
    };
    design.joints[1].at = [crank[0] * 2.5, crank[1] * 2.5];
    design.joints[2].at = end;
    let mut simulation = Simulation::new(&design, &design.positions());
    let steps = (1..=RATE as usize).find(|_| !simulation.step());
    assert!(steps.is_some());
    let mut drive = Drive::new(&design);
    assert!(!drive.turn_to(&[TAU]));
}

#[test]
fn test_a_link_gets_another_length_alone() {
    let mut design = four_bar(60.);
    let joints = with_lengths(&design, 6, &[(1, 2, 100.)]).unwrap();
    for (joint, at) in design.joints.iter_mut().zip(joints) {
        joint.at = at;
    }
    for (joints, length) in [
        ([1, 2], CRANK),
        ([2, 3], 100.),
        ([3, 4], ROCKER),
        ([1, 4], GROUND),
    ] {
        assert!((design.length_of(joints) - length).abs() < 1e-7);
    }
    assert!(with_lengths(&design, 6, &[(1, 2, 500.)]).is_none());
}

#[test]
fn test_a_hand_moves_the_links_without_changing_them() {
    let design = four_bar(60.);
    let rules = Rules::of(&design);
    let start = design.positions();
    let grip = Grip::new([1, 2], start[1], &start);
    // The mouse is outside the circle of the crank, which goes as near as it can.
    let pulled = rules.pull(&start, grip, [0., 200.]);
    close(pulled[1], [0., CRANK], 0.5);
    let [_, end] = exact(PI / 2.);
    close(pulled[2], end, 0.5);
}

#[test]
fn test_a_spring_on_a_turning_link_keeps_the_energy() {
    // A rod of 100 g and 100 mm turns against a spring at its end.
    let design = read(serde_json::json!({
        "version": 1, "has_gravity": true,
        "joints": [
            { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed" },
            { "id": 2, "name": "B", "at": [100, 0] },
            { "id": 3, "name": "C", "at": [100, 80], "ground": "fixed" },
        ],
        "links": [{ "id": 4, "name": "Rod", "joints": [1, 2], "mass": 100 }],
        "springs": [{ "id": 5, "name": "Spring", "joints": [2, 3],
                      "stiffness": 0.05, "rest_length": 40, "damping": 0 }],
    }));
    let mut simulation = Simulation::new(&design, &design.positions());
    let energy = |simulation: &Simulation| {
        let turning = simulation
            .measure(Item::Link(0), Quantity::AngularSpeed)
            .unwrap();
        let length = simulation
            .measure(Item::Spring(0), Quantity::Length)
            .unwrap();
        let height = simulation.positions()[1][1] / 2. / 1e3;
        let inertia = 0.1 * 0.1 * 0.1 / 3.;
        inertia * turning.to_radians().powi(2) / 2.
            + 50. * (length - 0.04).powi(2) / 2.
            + 0.1 * 9.81 * height
    };
    let (before, mut most_turned) = (energy(&simulation), 0_f64);
    for _ in 0..(RATE * 3.) as usize {
        assert!(simulation.step());
        let turned = simulation.measure(Item::Link(0), Quantity::Angle).unwrap();
        most_turned = most_turned.max(turned.abs());
        let error = (energy(&simulation) - before).abs() / before;
        assert!(error < 0.01, "{:.1}% of the energy is gone", error * 100.);
    }
    assert!(most_turned > 10., "it only turned by {most_turned}°");
}

#[test]
fn test_a_limited_motor_goes_there_and_back() {
    let presets = [
        Preset::Brisk,
        Preset::Smooth,
        Preset::GentleStart,
        Preset::GentleStop,
    ];
    for (preset, most_acceleration) in presets.into_iter().zip([None, None, Some(200.), None]) {
        let motion = Motion {
            curve: preset.points(),
            most_acceleration,
            most_torque: None,
        };
        motion.check().unwrap();
        for (start, speed) in [(0., 3.), (0.2, -3.), (1.5, 3.), (2., -3.), (2., 3.)] {
            let mut sweep = Sweep::new([0., 2.], start, speed, &motion).unwrap();
            assert!((sweep.state().0 - start).abs() < 1e-9, "{start} {speed}");
            let most = sweep.most_acceleration();
            assert!(most_acceleration.is_none_or(|limit: f64| most <= limit.to_radians() + 1e-9));
            let mut last = sweep.state();
            let (mut lowest, mut highest, mut fastest) = (2_f64, 0_f64, 0_f64);
            let steps = 20_000;
            let step = 2. * sweep.duration / f64::from(steps);
            for _ in 0..steps {
                sweep.advance(step);
                let (angle, speed) = sweep.state();
                // The speed is the change of the angle, and never jumps.
                let middle = (speed + last.1) / 2.;
                assert!(((angle - last.0) / step - middle).abs() < 1e-3);
                assert!((speed - last.1).abs() <= most * step * 1.001 + 1e-9);
                last = (angle, speed);
                (lowest, highest) = (lowest.min(angle), highest.max(angle));
                fastest = fastest.max(speed.abs());
            }
            assert!(lowest.abs() < 1e-6 && (highest - 2.).abs() < 1e-6);
            assert!((last.0 - start).abs() < 1e-6, "it is not back at {start}");
            assert!((fastest - sweep.speed).abs() < 1e-4);
        }
    }

    let mut design = four_bar(60.);
    design.joints[0].limits = Some([-40., 100.]);
    let mut simulation = Simulation::new(&design, &design.positions());
    let (mut lowest, mut highest) = (0_f64, 0_f64);
    for step in 0..(3. * RATE) as usize {
        assert!(simulation.step(), "locked at step {step}");
        if step % 100 == 0 {
            let angle = simulation.motor_angles()[0];
            let joints = simulation.positions();
            let [one, other] = exact(angle);
            close(joints[1], one, 0.01);
            close(joints[2], other, 0.01);
            lowest = lowest.min(angle.to_degrees());
            highest = highest.max(angle.to_degrees());
        }
    }
    assert!((lowest + 40.).abs() < 0.1 && (highest - 100.).abs() < 0.1);
}

#[test]
fn test_a_weight_rests_on_its_limit() {
    // A rod that would fall to -90° stops at the limit, also across the
    // direction where angles start again.
    for (at, limits, rest) in [
        ([50., 0.], [-30., 60.], -30.),
        ([-50., 0.], [120., 215.], 215.),
    ] {
        let design = read(serde_json::json!({
            "version": 1,
            "has_gravity": true,
            "joints": [
                { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed", "limits": limits },
                { "id": 2, "name": "B", "at": at },
            ],
            "links": [{ "id": 3, "name": "Rod", "joints": [1, 2] }],
        }));
        let mut simulation = Simulation::new(&design, &design.positions());
        for step in 0..(2. * RATE) as usize {
            assert!(simulation.step());
            assert_eq!(simulation.joint_past_limits(PUSHED), None, "at step {step}");
        }
        let angle = Hinge::of(&design, 0)
            .unwrap()
            .angle(&simulation.positions());
        assert!((angle - rest).abs() < 0.05, "{angle}° is not {rest}°");
    }
}

/// A wheel of 20 teeth with a motor, and one of 40 teeth beside it that lifts a
/// weight.
fn gear_pair(is_internal: bool) -> Design {
    let far = if is_internal { 20. } else { 60. };
    read(serde_json::json!({
        "version": 1,
        "has_gravity": true,
        "joints": [
            { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed",
              "motor": { "link": 5, "speed": 60 } },
            { "id": 2, "name": "B", "at": [10, 0] },
            { "id": 3, "name": "C", "at": [far, 0], "ground": "fixed" },
            { "id": 4, "name": "D", "at": [far + 100., 0] },
        ],
        "links": [
            { "id": 5, "name": "Small", "joints": [1, 2], "mass": 20 },
            { "id": 6, "name": "Large", "joints": [3, 4], "mass": 200 },
        ],
        "gears": [
            { "id": 7, "name": "Gears", "joints": [1, 3], "links": [5, 6],
              "teeth": [20, 40], "is_internal": is_internal },
        ],
    }))
}

#[test]
fn test_gears_turn_by_the_ratio_of_their_teeth() {
    for (is_internal, factor) in [(false, -0.5), (true, 0.5)] {
        let design = gear_pair(is_internal);
        let far = design.joints[2].at[0];
        let end = |angle: f64| [far + 100. * angle.cos(), 100. * angle.sin()];
        let mut drive = Drive::new(&design);
        assert_eq!(Rules::of(&design).freedom(&drive.joints, &design), 1);
        for step in 1..=24 {
            let turn = f64::from(step) * PI / 6.;
            assert!(drive.turn_to(&[turn]));
            close(drive.joints[3], end(turn * factor), 1e-6);
        }
        let mut simulation = Simulation::new(&design, &design.positions());
        let mut most = 0_f64;
        for step in 1..=(RATE as usize) {
            assert!(simulation.step());
            let turn = TAU * step as f64 / RATE;
            let missing = distance(simulation.positions()[3], end(turn * factor));
            most = most.max(missing);
        }
        assert!(most < 0.05, "the wheel is {most} mm behind");
    }
}

#[test]
fn test_the_motor_carries_a_weight_through_gears() {
    let mut design = gear_pair(false);
    design.joints[0].motor.as_mut().unwrap().speed = 1e-3;
    // The middle of the mass is on the axis of the large wheel but for its bar.
    let weight = {
        let link = &design.links[1];
        let bar = design.bar_mass(link);
        let discs = crate::mesh::discs(&design, link.id);
        let disc: f64 = discs.iter().map(|disc| Design::disc_mass(link, disc)).sum();
        0.2 * 9.81 * 0.05 * bar / (bar + disc)
    };
    let mut simulation = Simulation::new(&design, &design.positions());
    for _ in 0..(RATE as usize) {
        assert!(simulation.step());
    }
    let torque = |simulation: &Simulation| {
        simulation
            .measure(Item::Joint(0), Quantity::Torque)
            .unwrap()
    };
    // The large wheel is lowered on the other side, so the motor holds back.
    let held = torque(&simulation) + small_weight(&design);
    assert!(
        (held.abs() / (weight / 2.) - 1.).abs() < 0.02,
        "{held} {weight}"
    );

    design.joints[0].friction = 30.;
    let mut rubbing = Simulation::new(&design, &design.positions());
    for _ in 0..(RATE as usize) {
        assert!(rubbing.step());
    }
    let more = torque(&rubbing) - torque(&simulation);
    assert!((more - 0.03).abs() < 1e-3, "{more}");
}

/// What the motor needs less because of the link that it turns itself.
fn small_weight(design: &Design) -> f64 {
    let link = &design.links[0];
    let bar = design.bar_mass(link);
    let discs = crate::mesh::discs(design, link.id);
    let disc: f64 = discs.iter().map(|disc| Design::disc_mass(link, disc)).sum();
    -0.02 * 9.81 * 0.005 * bar / (bar + disc)
}

#[test]
fn test_a_planet_rolls_around_the_sun() {
    // A fixed ring of 60 teeth, a planet of 20 teeth, and a sun of 20 teeth.
    let design = read(serde_json::json!({
        "version": 1,
        "has_gravity": false,
        "joints": [
            { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed",
              "motor": { "link": 5, "speed": 60 } },
            { "id": 2, "name": "B", "at": [40, 0] },
            { "id": 3, "name": "C", "at": [40, 10] },
            { "id": 4, "name": "D", "at": [0, 10] },
        ],
        "links": [
            { "id": 5, "name": "Sun", "joints": [1, 4] },
            { "id": 6, "name": "Carrier", "joints": [1, 2] },
            { "id": 7, "name": "Planet", "joints": [2, 3] },
        ],
        "gears": [
            { "id": 8, "name": "Inner", "joints": [1, 2], "links": [5, 7], "teeth": [20, 20] },
            { "id": 9, "name": "Outer", "joints": [2, 1], "links": [7, null],
              "teeth": [20, 60], "is_internal": true },
        ],
    }));
    let carrier = |turn: f64| {
        let turn = turn * 20. / 80.;
        [40. * turn.cos(), 40. * turn.sin()]
    };
    let mut drive = Drive::new(&design);
    for step in 1..=48 {
        let turn = f64::from(step) * PI / 6.;
        assert!(drive.turn_to(&[turn]));
        close(drive.joints[1], carrier(turn), 1e-6);
    }
    close(drive.joints[2], design.joints[2].at, 1e-6);
    let mut simulation = Simulation::new(&design, &design.positions());
    for _ in 0..(RATE as usize) {
        assert!(simulation.step());
    }
    close(simulation.positions()[1], carrier(TAU), 0.05);
}

/// A cam that lifts a rod by 10 mm, which a spring can push back.
fn cam(speed: f64, stiffness: f64) -> Design {
    read(serde_json::json!({
        "version": 1,
        "has_gravity": true,
        "joints": [
            { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed",
              "motor": { "link": 6, "speed": speed } },
            { "id": 2, "name": "B", "at": [0, 15] },
            { "id": 3, "name": "C", "at": [0, 40], "ground": { "slider": { "angle": 90 } } },
            { "id": 4, "name": "D", "at": [0, 80], "ground": { "slider": { "angle": 90 } } },
            { "id": 5, "name": "E", "at": [0, 120], "ground": "fixed" },
        ],
        "links": [
            { "id": 6, "name": "Shaft", "joints": [1, 2] },
            { "id": 7, "name": "Rod", "joints": [3, 4], "mass": 100 },
        ],
        "springs": [
            { "id": 8, "name": "Spring", "joints": [4, 5], "stiffness": stiffness,
              "rest_length": 40, "damping": 0 },
        ],
        "cams": [
            { "id": 9, "name": "Cam", "joint": 1, "link": 6, "follower": 3, "roller": 5,
              "lift": 10, "angles": [90, 60, 120] },
        ],
    }))
}

#[test]
fn test_a_cam_lifts_its_roller_along_a_cycloid() {
    let lift = |turn: f64| {
        let share = |share: f64| 10. * (share - (TAU * share).sin() / TAU);
        match turn.to_degrees().rem_euclid(360.) {
            turn if turn < 90. => share(turn / 90.),
            turn if turn < 150. => 10.,
            turn if turn < 270. => 10. - share((turn - 150.) / 120.),
            _ => 0.,
        }
    };
    let design = cam(60., 0.5);
    let mut drive = Drive::new(&design);
    for step in 1..=72 {
        let turn = f64::from(step) * PI / 36.;
        assert!(drive.turn_to(&[turn]));
        close(drive.joints[2], [0., 40. + lift(turn)], 1e-6);
    }
    let mut simulation = Simulation::new(&design, &design.positions());
    for step in 1..=(RATE as usize) {
        assert!(simulation.step());
        let wanted = [0., 40. + lift(TAU * step as f64 / RATE)];
        close(simulation.positions()[2], wanted, 0.02);
    }
    assert_eq!(simulation.lifted_off(0.02), None);

    // Without a spring, the weight cannot follow a cam that turns this fast.
    let design = cam(600., 1e-6);
    let mut simulation = Simulation::new(&design, &design.positions());
    for _ in 0..(RATE as usize / 5) {
        assert!(simulation.step());
    }
    assert!(simulation.lifted_off(1.).is_some());
}

#[test]
fn test_a_cam_stays_within_its_outline() {
    let design = cam(60., 0.5);
    let track = crate::mesh::Track::of(&design, &design.cams[0]).unwrap();
    assert!(track.sharpest() > 5.);
    // The edge is as far from the middle of the roller as the roller is wide.
    for step in 0..36 {
        let turn = f64::from(step) * PI / 18.;
        let mut drive = Drive::new(&design);
        assert!(drive.turn_to(&[turn]));
        let edge = track.outline([0., 0.], turn, 5.);
        let nearest = edge
            .iter()
            .map(|at| distance(*at, drive.joints[2]))
            .fold(f64::INFINITY, f64::min);
        assert!((nearest - 5.).abs() < 0.05, "{nearest}");
    }
}

#[test]
fn test_friction_takes_energy_and_lets_a_joint_stick() {
    let pendulum = |degrees: f64, friction: f64| {
        let angle = degrees.to_radians();
        read(serde_json::json!({
            "version": 1,
            "has_gravity": true,
            "joints": [
                { "id": 1, "name": "A", "at": [0, 0], "ground": "fixed", "friction": friction },
                { "id": 2, "name": "B", "at": [100. * angle.sin(), -100. * angle.cos()] },
            ],
            "links": [{ "id": 3, "name": "Arm", "joints": [1, 2], "mass": 100 }],
        }))
    };
    // The weight turns the arm with 49.05 N·mm times the sine of its angle.
    let still = pendulum(20., 20.);
    let mut simulation = Simulation::new(&still, &still.positions());
    for _ in 0..(RATE as usize) {
        assert!(simulation.step());
    }
    close(simulation.positions()[1], still.joints[1].at, 0.01);

    let falling = pendulum(90., 10.);
    let mut simulation = Simulation::new(&falling, &falling.positions());
    let mut lowest = 0_f64;
    for _ in 0..(RATE as usize) {
        assert!(simulation.step());
        let [x, y] = simulation.positions()[1];
        lowest = lowest.min(x.atan2(-y));
    }
    // It swings until the friction has taken what the weight has lost.
    let reached = -lowest;
    let left = 49.05 * reached.cos() - 10. * (PI / 2. + reached);
    assert!(left.abs() < 0.5, "{} {left}", reached.to_degrees());
}

#[test]
fn test_a_slider_sticks_until_the_load_is_too_large() {
    let block = |friction: f64| {
        read(serde_json::json!({
            "version": 1,
            "has_gravity": true,
            "joints": [
                { "id": 1, "name": "A", "at": [0, 0], "ground": { "slider": { "angle": 90 } },
                  "slider_friction": friction },
                { "id": 2, "name": "B", "at": [0, 50], "ground": { "slider": { "angle": 90 } } },
            ],
            "links": [{ "id": 3, "name": "Rod", "joints": [1, 2], "mass": 100 }],
        }))
    };
    // It weighs 0.981 N.
    for (friction, fallen) in [(1.2, 0.), (0.4905, 9810. / 2. * 0.01 / 2.)] {
        let design = block(friction);
        let mut simulation = Simulation::new(&design, &design.positions());
        for _ in 0..(RATE as usize / 10) {
            assert!(simulation.step());
        }
        close(simulation.positions()[0], [0., -fallen], 0.05);
    }
}
