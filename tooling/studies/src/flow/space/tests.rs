use std::f64::consts::PI;

use super::*;
use crate::{
    document::Subject as _,
    flow::{Propeller, Wing},
};

fn look() -> Look {
    Look {
        tunnel: 1,
        ..Look::default()
    }
}

/// An empty tunnel for a fluid that moves 1 m in each second, in cells of 1 cm.
fn empty(size: [usize; 3]) -> Setup {
    Setup {
        size,
        cell: 0.01,
        origin: [0.; 3],
        speed: 1.,
        scale: Setup::scale_for(1.),
        density: 1.,
        viscosity: 1e-5,
        turbulence: 0.,
        length: 10.,
        part: Part {
            name: "Part",
            centre: [10.; 3],
            measure: "Chord",
            length: 10.,
            ends: ["Left", "Right"],
        },
        mirrors: 0,
        is_open: false,
        solid: vec![0; size.iter().product()],
        push: None,
        surfaces: Vec::new(),
        rake: Vec::new(),
        note: String::new(),
    }
}

fn space(setup: Setup, look: &Look) -> Space {
    Space::new(setup, look, 0).unwrap()
}

#[test]
fn an_empty_tunnel_has_an_even_flow() {
    let size = [80, 32, 32];
    let mut calm = space(empty(size), &look());
    calm.run_steps(3 * 80 * 13).unwrap();
    for at in [[10., 16., 16.], [70., 3., 28.], [40., 8., 5.]] {
        let [along, across, up, varied] = calm.mean_at(at);
        assert!((along - 1.).abs() < 0.01, "{along}");
        assert!(across.abs().max(up.abs()).max(varied) < 0.01);
    }

    let mut setup = empty(size);
    setup.turbulence = 0.1;
    let mut wild = space(setup, &look());
    wild.run_steps(4 * 80 * 13).unwrap();
    let [along, .., varied] = wild.mean_at([12., 16., 16.]);
    eprintln!("turbulence {varied} at {along}");
    assert!((along - 1.).abs() < 0.05, "{along}");
    assert!((0.05..0.13).contains(&varied), "{varied}");
}

#[test]
fn swirls_leave_a_cylinder_at_the_known_frequency() {
    let size = [176, 8, 96];
    let mut setup = empty(size);
    let grid = Grid { size, cell: 0.01 };
    let radius = 5.;
    setup.solid = grid.fill(|[x, _, z]| (x - 40.).hypot(z - 47.6) < radius);
    let thick = 2. * radius * setup.cell;
    // At a Reynolds number of 150 the swirls come regularly.
    setup.mirrors = 2;
    setup.viscosity = thick / 150.;
    let look = Look {
        probe: [38., 50., 58.],
        ..look()
    };
    let mut space = space(setup, &look);
    space.run_steps(20_000).unwrap();
    let frequency = space.strongest().expect("one frequency") * thick;
    eprintln!("Strouhal number {frequency}");
    // Measured: 0.18. Walls that are near make it a little faster.
    assert!((0.17..0.21).contains(&frequency), "{frequency}");
}

#[test]
fn a_propeller_blows_as_fast_as_momentum_asks_for() {
    for speed in [0., 8.] {
        let mut design = Propeller::default();
        design.test.speed = speed;
        design.test.look.tunnel = 1;
        let results = design.solve(None);
        let area = PI * (design.shape.diameter / 2e3).powi(2);
        let thrust = results.now.thrust;
        let setup = design.setup(&results.now);
        let (origin, reach) = (setup.origin, setup.push.as_ref().unwrap().reach as f64);
        let (cell, density) = (setup.cell, setup.density);
        drop(results);
        let mut space = space(setup, &design.test.look);
        space.run_steps(6_000).unwrap();
        // The momentum that goes through a plane behind it, within a circle.
        let behind = origin[0] + 0.9 * 2. * reach;
        let (mut push, mut swirl) = (0., 0.);
        let wide = (1.35 * reach) as i32;
        for y in -wide..=wide {
            for z in -wide..=wide {
                let (y, z) = (f64::from(y), f64::from(z));
                let at = [behind, origin[1] + y, origin[2] + z];
                let [along, across, up, _] = space.mean_at(at);
                push += density * along * (along - speed) * cell * cell;
                // Clockwise from behind is from up to the right.
                swirl += across * z - up * y;
            }
        }
        let fastest = (speed * speed + 2. * thrust / density / area).sqrt();
        let most = (0..reach as i32)
            .map(|up| space.mean_at([behind, origin[1], origin[2] + f64::from(up)])[0])
            .fold(0., f64::max);
        eprintln!(
            "at {speed}: thrust {thrust}, found {push}; fastest {most}, expected about {fastest}"
        );
        assert!((push / thrust - 1.).abs() < 0.25);
        assert!(swirl > 0.);
    }
}

/// How much the flow turns around a box in the plane of the section.
fn around(space: &Space, middle: [f64; 3], wide: i32, high: i32) -> f64 {
    let at = |x: i32, z: i32| {
        let place = [
            middle[0] + f64::from(x),
            middle[1],
            middle[2] + f64::from(z),
        ];
        space.mean_at(place)
    };
    let along = (-wide..=wide).map(|x| at(x, high)[0] - at(x, -high)[0]);
    let up = (-high..=high).map(|z| at(-wide, z)[2] - at(wide, z)[2]);
    along.sum::<f64>() + up.sum::<f64>()
}

#[test]
fn waves_do_not_grow_in_a_long_time() {
    let mut calm = space(empty([122, 81, 61]), &look());
    calm.run_steps(5_000).unwrap();
    let [along, across, up, varied] = calm.mean_at([12., 24., 42.]);
    assert!((along - 1.).abs() < 0.002, "{along}");
    let extra = across.abs().max(up.abs()).max(varied);
    assert!(extra < 0.002, "{extra}");
}

#[test]
fn a_known_force_turns_the_flow_as_it_should() {
    let mut setup = empty([120, 8, 60]);
    setup.mirrors = 2;
    setup.origin = [45., -0.5, 29.5];
    // What a chord of 20 cells with a lift coefficient of 0.6 needs.
    let force = 0.5 * 0.6 * 20. * SPEED * SPEED;
    setup.push = Some(Push {
        by: PushedBy::Wing { slope: 0. },
        reach: 9.,
        spread: 5.,
        stations: vec![[0., -force as f32]; Setup::STATIONS],
    });
    let origin = setup.origin;
    let mut space = space(setup, &look());
    space.run_steps(3_500).unwrap();
    let lift = 2. * around(&space, [origin[0], 4., origin[2]], 15, 12) / 20.;
    assert!((lift - 0.6).abs() < 0.04, "{lift}");
}

#[test]
fn a_wing_turns_the_flow_down_and_its_stall_makes_it_wild() {
    let wakes = [4., 20.].map(|angle| {
        let mut design = Wing::default();
        design.test.angle = angle;
        design.test.look.tunnel = 1;
        let results = design.solve(None);
        let setup = design.setup(&results.now);
        let (origin, size) = (setup.origin, setup.size);
        let half = design.shape.span / 2. / setup.cell;
        let chord = design.shape.root / setup.cell;
        let now = results.now.clone();
        drop(results);
        let mut space = space(setup, &design.test.look);
        space.run_steps(4_000).unwrap();
        let place = |share: f64, along: f64, up: f64| {
            [
                origin[0] + along * chord,
                share * half,
                origin[2] + up * chord,
            ]
        };
        if angle < 10. {
            let turn = around(
                &space,
                place(0.1, 0.25, 0.),
                (1.5 * chord) as i32,
                (0.8 * chord) as i32,
            );
            let lift = 2. * turn / chord / design.speed();
            let wanted = now.pieces.iter().find(|piece| piece[0] > 0.).unwrap()[1];
            eprintln!("lift near the root {lift}, calculated {wanted}");
            assert!((0.55..1.15).contains(&(lift / wanted)));
            assert!(space.mean_at(place(0.5, 2.5, -0.5))[2] < 0.);
            assert!(space.mean_at(place(1.2, 2.5, -0.5))[2] > 0.);
        }
        let heights = (1..size[2] - 1).map(|z| [origin[0] + 2. * chord, 0.4 * half, z as f64]);
        let wake = heights.map(|at| space.mean_at(at)[3] / design.speed());
        wake.fold(0., f64::max)
    });
    eprintln!("turbulence in the wake {wakes:?}");
    assert!(wakes[1] > 2. * wakes[0] && wakes[1] > 0.08);
}

#[test]
fn a_layer_shows_what_is_in_the_tunnel() {
    let design = |look: Look, view: usize| {
        let mut design = Wing::default();
        design.test.look = look;
        design.test.view = view;
        design
    };
    for layer in 0..3 {
        for tilt in [0., 35., 90.] {
            let look = Look {
                layer,
                tilt,
                place: 20.,
                ..look()
            };
            let mut setup = empty([80, 32, 40]);
            setup.scale = Setup::scale_for(1.);
            let layers = look.layers(&setup);
            let shown = &layers[0];
            let middle = shown.at(shown.width / 2, shown.height / 2);
            assert!((middle[layer] - 0.2 * (setup.size[layer] - 1) as f64).abs() < 1.);
            let normal = shown.normal.iter().map(|side| side * side).sum::<f64>();
            assert!((normal - 1.).abs() < 1e-9);
            // The corners of the tunnel that the layer reaches are on it.
            let inside = (0..shown.width * shown.height).filter(|index| {
                let at = shown.at(index % shown.width, index / shown.width);
                (0..3).all(|side| at[side] >= 0. && at[side] <= (setup.size[side] - 1) as f64)
            });
            assert!(inside.count() > 32 * 32);

            // The second one stands on it, whichever way it is chosen to lie.
            for crossing in [1, 2] {
                let look = Look {
                    crossing,
                    crossing_place: 70.,
                    ..look.clone()
                };
                let layers = look.layers(&setup);
                let second = &layers[1];
                let turn = shown.normal.iter().zip(second.normal);
                assert!(turn.map(|(one, other)| one * other).sum::<f64>().abs() < 1e-9);
                assert_ne!(second.axis, layer);
                let middle = second.at(second.width / 2, second.height / 2);
                let place = 0.7 * (setup.size[second.axis] - 1) as f64;
                assert!((middle[second.axis] - place).abs() < 1.);
            }
            let alone = Look {
                crossing: 0,
                ..look
            };
            assert_eq!(alone.layers(&setup).len(), 1);
        }
    }

    // Looking in another way neither calculates nor starts again.
    let first = design(look(), 0);
    let mut results = first.solve(None);
    let run = |results: &mut <Wing as crate::document::Subject>::Results, design: &Wing| {
        let moment = crate::document::Moment {
            is_running: true,
            elapsed: 0.02,
            known_shape: Some(1),
        };
        design.picture(results, &moment)["space"].clone()
    };
    let picture = run(&mut results, &first);
    assert!(picture["shape"].is_null() && picture["state"].is_string());
    let mut moved = first.clone();
    moved
        .act(&results, "move_layer", json!({ "layer": 0, "place": 0.25 }))
        .unwrap();
    moved
        .act(&results, "move_layer", json!({ "layer": 1, "place": 0.3 }))
        .unwrap();
    let wrong = json!({ "layer": 2, "place": 0.3 });
    assert!(moved.act(&results, "move_layer", wrong).is_err());
    assert_eq!(
        (moved.test.look.place, moved.test.look.crossing_place),
        (25., 30.)
    );
    moved.test.view = 3;
    let mut results = moved.solve(Some(results));
    let picture = run(&mut results, &moved);
    assert_eq!(picture["shape_id"], 1);
    assert_eq!(picture["view"], "Turbulence");
    assert_eq!(picture["layers"].as_array().unwrap().len(), 2);
    moved.test.angle = 9.;
    let mut results = moved.solve(Some(results));
    let picture = run(&mut results, &moved);
    assert_eq!(picture["shape_id"], 2);
    assert!(picture["shape"].is_array());

    // The switch comes back to the same tunnel, and only it knows turbulence.
    moved.test.look.tunnel = 2;
    moved.test.look.space = 2;
    let switch = |moved: &mut Wing, results: &_, is_on: bool| {
        let params = json!({ "is_on": is_on });
        moved.act(results, "show_space", params).unwrap();
        moved.check().unwrap();
    };
    switch(&mut moved, &results, false);
    assert_eq!((moved.test.look.tunnel, moved.test.view), (0, 0));
    let mut results = moved.solve(Some(results));
    assert!(run(&mut results, &moved).is_null());
    switch(&mut moved, &results, true);
    assert_eq!(moved.test.look.tunnel, 2);
}
