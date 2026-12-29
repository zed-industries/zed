use std::f64::consts::{PI, TAU};

use serde_json::{Value, json};

use super::{
    aerofoil::Aerofoil,
    fluid::{Fluid, FluidKind},
    marine::{self, Series},
    propeller::{Piece, Propeller, Rotor},
    section::{Polar, Section, Stream},
    study::{Conditions, Measured as _},
    tunnel::Tunnel,
    wing::Wing,
};
use crate::{chart::Chart, document::Subject};

fn assert_near(value: f64, wanted: f64, room: f64) {
    assert!((value - wanted).abs() <= room, "{value} is not {wanted}");
}

/// Measured by NACA (report 824) at a Reynolds number of three million.
#[test]
fn sections_are_close_to_measurements() {
    for (shape, zero, moment, most) in [
        ([0., 40., 12.], 0., 0., 1.5),
        ([2., 40., 12.], -2.1, -0.047, 1.6),
        ([4., 40., 12.], -4., -0.09, 1.65),
    ] {
        let section = Section::new(&Aerofoil::naca(shape[0], shape[1], shape[2]));
        let polar = Polar::new(&section, &Stream::calm(3e6));
        assert_near(polar.zero(), zero, 0.35);
        let slope = (polar.at(4.).lift - polar.at(0.).lift) / 4.;
        assert_near(slope, 0.107, 0.005);
        assert_near(polar.at(0.).drag, 0.0062, 0.001);
        assert_near(polar.at(0.).moment, moment, 0.015);
        assert_near(polar.most().1, most, 0.18 * most);
        // Slower or smaller sections stall earlier and drag more.
        let small = Polar::new(&section, &Stream::calm(1e5));
        assert!(small.most().1 < 0.8 * polar.most().1);
        assert!(small.at(0.).drag > 1.5 * polar.at(0.).drag);
    }
}

#[test]
fn a_straight_wing_follows_the_theory_of_prandtl() {
    let mut wing = Wing::default();
    wing.aerofoil = Aerofoil::naca(0., 40., 12.);
    wing.shape.twist = 0.;
    wing.shape.tip = wing.shape.root;
    wing.shape.span = 8. * wing.shape.root;
    let results = wing.solve(None);
    let at = |angle: f64| {
        let found = results.flights.iter().find(|(own, _)| *own == angle);
        found.unwrap().1.clone()
    };
    let section = Polar::new(
        &Section::new(&wing.aerofoil),
        &Stream::calm(wing.fluid.reynolds(wing.test.speed, wing.shape.root)),
    );
    let slope = section.at(4.).lift / 4_f64.to_radians();
    // For a rectangle with this aspect ratio, Glauert gives 0.21 and 0.055.
    let wanted = slope / (1. + slope / (PI * 8.) * 1.21);
    assert_near(at(4.).lift / 4_f64.to_radians(), wanted, 0.03 * wanted);
    let flight = at(4.);
    let ideal = flight.lift * flight.lift / (PI * 8.);
    assert_near(flight.induced / ideal, 1.055, 0.03);
    assert_near(at(0.).lift, 0., 1e-6);
}

/// The propeller APC Slow Flyer 10x4.7, measured by the University of
/// Illinois at 6023 turns a minute. The shape of its section is not
/// published, so the camber here was chosen to fit: it moves all lines
/// together, but cannot give them the right slope.
#[test]
fn a_propeller_follows_measurements() {
    const SHAPE: [[f64; 3]; 18] = [
        [0.15, 0.109, 21.11],
        [0.20, 0.132, 23.90],
        [0.25, 0.156, 24.65],
        [0.30, 0.176, 24.11],
        [0.35, 0.193, 22.78],
        [0.40, 0.206, 21.01],
        [0.45, 0.216, 19.00],
        [0.50, 0.223, 17.06],
        [0.55, 0.226, 15.33],
        [0.60, 0.225, 13.82],
        [0.65, 0.219, 12.51],
        [0.70, 0.210, 11.36],
        [0.75, 0.197, 10.27],
        [0.80, 0.179, 9.32],
        [0.85, 0.157, 8.36],
        [0.90, 0.130, 7.27],
        [0.95, 0.087, 6.15],
        [1.00, 0.042, 5.04],
    ];
    let radius = 0.127;
    let pieces = SHAPE.windows(2).map(|pair| {
        let middle = |index: usize| (pair[0][index] + pair[1][index]) / 2.;
        Piece {
            radius: middle(0) * radius,
            width: (pair[1][0] - pair[0][0]) * radius,
            chord: middle(1) * radius,
            angle: middle(2),
        }
    });
    let fluid = Fluid::default();
    let conditions = Conditions::default();
    let rotor = Rotor {
        fluid: &fluid,
        conditions: &conditions,
        radius,
        blades: 2,
        pieces: pieces.collect(),
    };
    let section = Section::new(&Aerofoil::naca(6.5, 40., 9.));
    let turns: f64 = 6023. / 60.;
    let polars = rotor.polars(&section, turns * TAU, 5.);
    for (advance, thrust, power) in [
        (0.192, 0.1009, 0.0484),
        (0.315, 0.0805, 0.0444),
        (0.407, 0.0629, 0.0399),
        (0.477, 0.0480, 0.0354),
    ] {
        let speed = advance * turns * 2. * radius;
        let flight = rotor.fly(&polars, turns * TAU, speed);
        let unit = fluid.density() * turns.powi(2) * (2. * radius).powi(4);
        assert_near(flight.thrust / unit, thrust, 0.08 * thrust);
        let own = flight.torque * TAU / unit / (2. * radius);
        assert_near(own, power, 0.15 * power);
    }
}

#[test]
fn a_propeller_works_standing_still_and_braking() {
    let mut propeller = Propeller::default();
    for (speed, pushes) in [(0., true), (8., true), (40., false)] {
        propeller.test.speed = speed;
        let results = propeller.solve(None);
        assert_eq!(results.now.thrust > 0., pushes);
        assert!(results.now.torque.is_finite());
        let brakes = Propeller::warnings(&results);
        assert_eq!(brakes.iter().any(|it| it.contains("brakes")), !pushes);
        let charts = serde_json::to_string(&Propeller::charts(&results)).unwrap();
        assert!(!charts.contains("null"));
    }
}

#[test]
fn fluids_have_the_known_properties() {
    let mut fluid = Fluid::default();
    assert_near(fluid.density(), 1.225, 0.001);
    assert_near(fluid.viscosity(), 1.79e-5, 0.01e-5);
    assert_near(fluid.speed_of_sound().unwrap(), 340.3, 0.3);
    fluid.kind = FluidKind::Water;
    fluid.temperature = 20.;
    assert_near(fluid.density(), 998.2, 0.2);
    assert_near(fluid.viscosity(), 1.002e-3, 0.02e-3);
    // Water boils on a fast blade near the surface, and later far below.
    let near = fluid.cavitation(15.).unwrap();
    fluid.depth = 50.;
    assert!(near < 1. && fluid.cavitation(15.).unwrap() > 5.);
}

#[test]
fn the_wind_tunnel_stays_calm_and_shows_lift() {
    let mut tunnel = Tunnel::new();
    let outline = Aerofoil::naca(2., 40., 12.).outline(120, 0.);
    tunnel.place(&outline, 5., 1e6);
    for _ in 0..3_000 {
        tunnel.step();
    }
    let [over, _] = tunnel.speed_at(62, 60);
    let [under, _] = tunnel.speed_at(62, 34);
    assert!(over > under + 0.1, "{over} over, {under} under");
    assert!((tunnel.speed_at(5, 46)[0] - 1.).abs() < 0.1);
    // Turning the section in the flow must not shake it apart.
    for angle in [25., -10., 0.] {
        tunnel.place(&outline, angle, 1e6);
        for _ in 0..1_000 {
            tunnel.step();
        }
    }
    for view in 0..3 {
        let picture = tunnel.picture(view, 0.);
        let size = picture["width"].as_u64().unwrap() * picture["height"].as_u64().unwrap();
        assert_eq!(picture["cells"].as_str().unwrap().len() as u64, 2 * size);
    }
    assert!(tunnel.speed_at(150, 46)[0].is_finite());
}

#[test]
fn parts_follow_the_design_and_refuse_wrong_options() {
    let wing = Wing::default();
    let results = wing.solve(None);
    let part = wing.ask(&results, "solid", json!({})).unwrap();
    let points = part["commands"][1]["params"]["points"].as_array().unwrap();
    let across = points.iter().map(|point| point[0].as_f64().unwrap());
    let (low, high) = across.fold((0_f64, 0_f64), |(a, b), x| (a.min(x), b.max(x)));
    assert_near(high - low, wing.shape.root * 1e3, 0.5);
    let wrong = json!({ "options": { "edge": "500" } });
    assert!(wing.ask(&results, "solid", wrong).is_err());

    let mut propeller = Propeller::default();
    let results = propeller.solve(None);
    let nose = |propeller: &Propeller| {
        let part = propeller.ask(&results, "solid", json!({})).unwrap();
        let points = part["commands"][33]["params"]["points"].as_array().unwrap();
        points[points.len() / 2][0].as_f64().unwrap()
    };
    let right = nose(&propeller);
    propeller.shape.is_left_handed = true;
    assert_near(nose(&propeller), -right, 1e-9);
}

#[test]
fn files_with_impossible_values_are_refused() {
    for text in [r#"{"shape":{"span":0}}"#, r#"{"test":{"view":9}}"#] {
        let wing: Wing = serde_json::from_str(text).unwrap();
        assert!(wing.check().is_err());
    }
    let propeller: Propeller = serde_json::from_str(r#"{"shape":{"hub":250}}"#).unwrap();
    assert!(propeller.check().is_err());
}

#[test]
fn a_wing_settles_out_to_its_tips() {
    let wing = Wing::default();
    let results = wing.solve(None);
    let pieces = &results.now.pieces;
    for (left, right) in pieces.iter().zip(pieces.iter().rev()) {
        assert_near(left[0], -right[0], 1e-9);
        assert_near(left[1], right[1], 1e-4);
        assert_near(left[2], right[2], 1e-3);
    }
    let half = &pieces[..pieces.len() / 2];
    assert!(half.windows(2).all(|pair| pair[0][2] < pair[1][2] + 0.1));
    assert_eq!(wing.stalled(&results.polars, &results.now), None);
}

#[test]
fn turbulence_and_grains_move_the_transition() {
    let section = Section::new(&Aerofoil::naca(0., 40., 12.));
    let at = |turbulence: f64, grains: f64| {
        let stream = Stream {
            reynolds: 6e6,
            turbulence,
            grains,
        };
        Polar::new(&section, &stream)
    };
    let (calm, stormy, rough) = (at(0.0007, 0.), at(0.02, 0.), at(0.0007, 4.6e-4));
    let first = |polar: &Polar| polar.at(0.).transition[0];
    assert!(first(&calm) > 0.3 && first(&stormy) < 0.15 && first(&rough) < 0.02);
    // Turbulent from the nose, both sides drag as a flat plate and a little
    // more: Prandtl and Schlichting give 0.0065 for the plate.
    let drag = |polar: &Polar| polar.at(0.).drag;
    assert!(
        (0.007..0.0095).contains(&drag(&stormy)),
        "{}",
        drag(&stormy)
    );
    // Measured by NACA with grains near the nose only: about 1.0.
    assert_near(rough.most().1, 1., 0.15);
    // Small grains lie inside the layer and do nothing.
    assert_near(drag(&at(0.0007, 1e-6)), drag(&calm), 1e-9);
}

#[test]
fn sea_water_and_typed_fluids_have_the_known_properties() {
    let mut fluid = Fluid {
        kind: FluidKind::SeaWater,
        temperature: 20.,
        ..Fluid::default()
    };
    assert_near(fluid.density(), 1024.8, 0.3);
    assert_near(fluid.viscosity(), 1.077e-3, 0.025e-3);
    assert_near(fluid.speed_of_sound().unwrap(), 1522., 5.);
    assert_near(fluid.vapour_pressure().unwrap(), 2290., 40.);
    fluid.temperature = 0.;
    assert_near(fluid.density(), 1028.1, 0.3);
    fluid.temperature = 20.;
    // Another fluid starts with the properties of the last one.
    let wanted = [fluid.density(), fluid.pressure(), fluid.viscosity() * 1e6];
    let mut fields = fluid.fields(0).into_iter();
    fields.find(|it| it.row == 0).unwrap().set("3").unwrap();
    drop(fields);
    assert_eq!(fluid.kind, FluidKind::Other);
    let typed = [fluid.density(), fluid.pressure(), fluid.viscosity() * 1e6];
    for (typed, wanted) in typed.into_iter().zip(wanted) {
        assert_near(typed, wanted, 1e-3 * wanted);
    }
    assert!(fluid.cavitation(10.).is_some());
    let mut fields = fluid.fields(0).into_iter();
    fields.find(|it| it.row == 8).unwrap().set("Never").unwrap();
    drop(fields);
    assert!(fluid.cavitation(10.).is_none());
    // Files from before still open.
    let old: Fluid = serde_json::from_str(r#"{"kind":"other","density":900.0}"#).unwrap();
    assert_eq!(old.density(), 900.);
}

fn set(wing: &mut Wing, section: usize, row: usize, text: &str) {
    let mut fields = wing.fields().into_iter();
    let field = fields.find(|it| (it.section, it.row) == (section, row));
    field.unwrap().set(text).unwrap();
}

#[test]
fn a_test_is_given_by_other_numbers() {
    let mut wing = Wing::default();
    let speed = wing.speed();
    for given in ["1", "2", "0"] {
        set(&mut wing, 3, 4, given);
        assert_near(wing.speed(), speed, 0.002 * speed);
    }
    set(&mut wing, 3, 4, "2");
    set(&mut wing, 3, 6, "0.2");
    assert_near(wing.speed(), 68.1, 0.2);
    // The speed of sound of another fluid may be missing.
    set(&mut wing, 0, 0, "3");
    wing.check().unwrap();
    set(&mut wing, 0, 6, "Leave out");
    assert!(wing.check().is_err());
}

#[test]
fn moments_follow_the_theory_of_thin_wings() {
    // Without sweep and camber, all lift acts at a quarter of the chord.
    let mut wing = Wing::default();
    wing.aerofoil = Aerofoil::naca(0., 40., 12.);
    wing.shape.twist = 0.;
    wing.shape.tip = wing.shape.root;
    let quarter = wing.shape.root / 4.;
    let point = |wing: &Wing| *wing.outcomes().last().unwrap();
    assert_near(point(&wing), quarter, 0.03 * wing.shape.root);
    // Sweep moves it back with the middle of the lift.
    wing.shape.sweep = 20.;
    let back = wing.shape.span / 4. * 20_f64.to_radians().tan();
    assert_near(point(&wing), quarter + back, 0.12 * back);
    // Around a point ahead of the neutral point, more lift lowers the nose.
    let slope = |centre: f64| {
        let mut wing = wing.clone();
        wing.test.centre = Some(centre);
        let results = wing.solve(None);
        let charts = Wing::charts(&results);
        let moments = charts.iter().find(|it| it.id == "moment").unwrap();
        let points = &moments.lines[0].points;
        let warns = Wing::warnings(&results);
        let warns = warns.iter().any(|it| it.contains("neutral point"));
        (points[6][1] - points[4][1], warns)
    };
    let neutral = *wing.outcomes().last().unwrap();
    assert!(slope(neutral - 0.05).0 < 0. && !slope(neutral - 0.05).1);
    assert!(slope(neutral + 0.05).0 > 0. && slope(neutral + 0.05).1);
    // The camber alone pulls the nose down.
    wing.aerofoil = Aerofoil::naca(4., 40., 12.);
    wing.shape.sweep = 0.;
    let results = wing.solve(None);
    let level = results.flights.iter().find(|(angle, _)| *angle == -4.);
    assert_near(level.unwrap().1.moment, -0.09, 0.02);
}

#[test]
fn aerofoils_from_files_fly_like_the_original() {
    let original = Aerofoil::naca(2., 40., 12.);
    let points = original.outline(60, 0.004);
    let line = |[x, y]: &[f64; 2]| format!(" {:.6}  {:.6}\n", x * 250. + 3., y * 250. - 2.);
    // Selig begins with the upper side, and both ends are drawn.
    let selig: String = points.iter().rev().map(line).collect();
    let nose = points.len() / 2;
    let one: String = points[nose..].iter().map(line).collect();
    let other: String = points[..=nose].iter().rev().map(line).collect();
    let counts = format!("{}. {}.\n\n", points.len() - nose, nose + 1);
    let lednicer = format!("My Wing\n{counts}{one}\n{other}");
    let wanted = Polar::new(&Section::new(&original), &Stream::calm(1e6));
    for (text, name) in [(selig, "wing"), (lednicer, "My Wing")] {
        let mut read = Aerofoil::default();
        read.import("wing", &text).unwrap();
        assert_eq!(read.name(), name);
        let polar = Polar::new(&Section::new(&read), &Stream::calm(1e6));
        for angle in [-4., 0., 4., 8.] {
            assert_near(polar.at(angle).lift, wanted.at(angle).lift, 0.02);
            assert_near(polar.at(angle).drag, wanted.at(angle).drag, 0.0006);
        }
        assert!(
            read.readings()[1].starts_with("Thickness = 12.0% at "),
            "{:?}",
            read.readings()
        );
        // It stays in the file of the wing.
        let saved = serde_json::to_string(&read).unwrap();
        assert_eq!(serde_json::from_str::<Aerofoil>(&saved).unwrap(), read);
    }
    for wrong in [
        "",
        "hello\n1 0\n0 0",
        "a\n1 0\n0.5 nan",
        &"0.5 0.1\n".repeat(20),
    ] {
        assert!(
            Aerofoil::default().import("wrong", wrong).is_err(),
            "{wrong}"
        );
    }
}

fn chart<'a>(charts: &'a [Chart], id: &str) -> &'a Chart {
    charts.iter().find(|chart| chart.id == id).unwrap()
}

#[test]
fn designs_are_compared_and_swept() {
    let mut wing = Wing::default();
    let results = wing.solve(None);
    wing.act(&results, "compare", json!({ "name": "Before" }))
        .unwrap();
    wing.shape.span = 3.;
    wing.plots = Some(["lift", "sweep"].map(Into::into).to_vec());
    wing.sweep.outcome = 0;
    wing.check().unwrap();
    let started = std::time::Instant::now();
    let results = wing.solve(Some(results));
    println!("SWEEP {:?}", started.elapsed());
    assert!(started.elapsed().as_millis() < 1_500);
    let charts = Wing::charts(&results);
    let lift = chart(&charts, "lift");
    assert_eq!(lift.lines.last().unwrap().name, "Before");
    let sweep = chart(&charts, "sweep");
    assert_eq!(sweep.title, "Lift by Angle");
    let [own, other] = [0, 1].map(|index| &sweep.lines[index].points);
    assert_eq!((own.len(), other.len()), (25, 25));
    assert!(own.iter().zip(other).all(|(own, other)| own[1] > other[1]));
    // The sweep passes through the design as it is.
    let now = own
        .iter()
        .find(|point| point[0] == wing.test.angle)
        .unwrap();
    assert_near(now[1], wing.outcomes()[0], 1e-6);
    assert!(Wing::readings(&results, 4)[1].starts_with("Lift: "));
    let table = lift.table();
    let head =
        r#""Angle (°)","Wing: Lift Coefficient","Angle (°)","Section Alone: Lift Coefficient","#;
    assert!(table.starts_with(head), "{table}");

    // Choosing another value starts with a range that suits it.
    let names: Vec<_> = wing
        .fields()
        .into_iter()
        .filter(|it| it.section == 4)
        .map(|it| it.name)
        .collect();
    assert_eq!(names, ["Sweep", "From", "To", "Show"]);
    set(&mut wing, 4, 0, "7");
    assert_ne!((wing.sweep.section, wing.sweep.row), (3, 1));
    set(&mut wing, 4, 1, "1");
    assert_eq!(wing.sweep.from, 1.);
    wing.check().unwrap();

    let text = serde_json::to_string(&Wing::default()).unwrap();
    wing.act(&results, "compare", json!({ "name": "File", "text": text }))
        .unwrap();
    assert_eq!(*wing.compared.as_ref().unwrap().design, Wing::default());
    let other = serde_json::to_string(&Propeller::default()).unwrap();
    assert!(
        wing.act(
            &results,
            "compare",
            json!({ "name": "File", "text": other })
        )
        .is_err()
    );
    wing.act(&results, "stop_comparing", json!({})).unwrap();
    assert!(wing.compared.is_none());

    let mut propeller = Propeller::default();
    propeller.plots = Some(vec!["sweep".into()]);
    propeller
        .act(
            &propeller.solve(None),
            "compare",
            json!({ "name": "Before" }),
        )
        .unwrap();
    propeller.shape.pitch = 150.;
    let results = propeller.solve(None);
    let charts = Propeller::charts(&results);
    let sweep = chart(&charts, "sweep");
    assert_eq!(sweep.title, "Efficiency by Forward Speed");
    assert!(sweep.lines.iter().all(|line| line.points.len() > 10));
}

#[test]
fn the_b_series_has_its_published_values() {
    // An example of the Massachusetts Institute of Technology.
    let series = Series {
        blades: 5,
        area: 0.75,
        pitch: 1.,
    };
    for (advance, share) in [(0.64, 0.61), (0.74, 0.67)] {
        let found = marine::efficiency(advance, series.at(advance));
        assert_near(found, share, 0.005);
    }
    assert_near(series.at(0.638)[0], 0.544 * 0.638_f64.powi(2), 0.001);
    assert!(series.problem().is_none());
    assert!(
        Series {
            pitch: 0.3,
            ..series
        }
        .problem()
        .is_some()
    );
}

/// The propellers B4-40 and B4-70 as they were built, in water, against the
/// measurements of the series.
#[test]
fn a_propeller_in_water_follows_the_b_series() {
    // The chord, against the diameter, the area ratio, and the blades. Then
    // the pitch against that of the tip.
    const SHAPE: [[f64; 3]; 9] = [
        [0.2, 1.662, 0.822],
        [0.3, 1.882, 0.887],
        [0.4, 2.050, 0.950],
        [0.5, 2.152, 0.992],
        [0.6, 2.187, 1.],
        [0.7, 2.144, 1.],
        [0.8, 1.970, 1.],
        [0.9, 1.582, 1.],
        [1.0, 0.2, 1.],
    ];
    let fluid = Fluid {
        kind: FluidKind::Water,
        depth: 50.,
        ..Fluid::default()
    };
    let conditions = Conditions::default();
    let (diameter, turns) = (0.5, 10.);
    for area in [0.4, 0.7] {
        let series = Series {
            blades: 4,
            area,
            pitch: 1.,
        };
        let pieces = SHAPE.windows(2).flat_map(|pair| {
            (0..3).map(move |step| {
                let share = (f64::from(step) + 0.5) / 3.;
                let between =
                    |index: usize| pair[0][index] + (pair[1][index] - pair[0][index]) * share;
                let radius = between(0) * diameter / 2.;
                Piece {
                    radius,
                    width: (pair[1][0] - pair[0][0]) / 3. * diameter / 2.,
                    chord: between(1) * diameter * area / 4.,
                    angle: (series.pitch * between(2) * diameter)
                        .atan2(TAU * radius)
                        .to_degrees(),
                }
            })
        });
        let rotor = Rotor {
            fluid: &fluid,
            conditions: &conditions,
            radius: diameter / 2.,
            blades: 4,
            pieces: pieces.collect(),
        };
        // The sections are flat below, so half of their thickness is camber.
        let thickness = (0.0217 - 0.0014 * 4.) / (2.144 * area / 4.) * 100.;
        let section = Section::new(&Aerofoil::naca(thickness / 2., 50., thickness));
        let polars = rotor.polars(&section, turns * TAU, 3.);
        for advance in [0.2, 0.4, 0.6, 0.8] {
            let flight = rotor.fly(&polars, turns * TAU, advance * turns * diameter);
            let unit = fluid.density() * turns.powi(2) * diameter.powi(4);
            let own = [flight.thrust / unit, flight.torque / unit / diameter];
            let [thrust, torque] = series.at(advance);
            // Little thrust is left at the end, so the same error counts more.
            let room = if advance < 0.7 { 0.16 } else { 0.26 };
            assert_near(own[0], thrust, room * thrust);
            assert_near(own[1], torque, 0.25 * torque);
        }
    }
}

#[test]
fn a_ship_propeller_is_compared_and_warned_about() {
    let mut propeller: Propeller = serde_json::from_value(json!({
        "fluid": { "kind": "sea_water", "depth": 1. },
        "shape": {
            "diameter": 500., "pitch": 450., "blades": 4, "hub": 100.,
            "root": 110., "middle": 150., "tip": 80.,
        },
        "test": { "turns": 600., "speed": 3. },
    }))
    .unwrap();
    propeller.check().unwrap();
    assert_near(propeller.shape.area_ratio(), 0.51, 0.02);
    let results = propeller.solve(None);
    let charts = Propeller::charts(&results);
    let open = chart(&charts, "open_water");
    assert_eq!(open.lines.len(), 6);
    let [own, series] = [0, 3].map(|line| open.lines[line].points[0][1]);
    assert_near(own, series, 0.3 * series);
    assert!(chart(&charts, "cavitation").lines[1].points.len() > 5);
    let says = |results: &_, text: &str| {
        let readings = Propeller::readings(results, 3).join("; ");
        assert!(readings.contains(text), "{readings}");
    };
    says(&results, "B-series: KT");
    says(&results, "Keller");
    assert!(marine::least_area(4, 1e4, 1e5, 0.5) > 0.2);

    propeller.test.turns = 1_500.;
    let results = propeller.solve(None);
    let warnings = Propeller::warnings(&results).join("; ");
    assert!(warnings.contains("Keller"), "{warnings}");
    propeller.shape.blades = 1;
    says(&propeller.solve(None), "no such propeller");
    // Air does not boil.
    let charts = Propeller::charts(&Propeller::default().solve(None));
    assert!(charts.iter().all(|chart| chart.id != "cavitation"));
    assert_eq!(chart(&charts, "open_water").lines.len(), 3);
}

/// Skew turns the sections around the axis, and rake moves them to the back.
#[test]
fn skew_and_rake_lean_the_blades() {
    let mut propeller = Propeller::default();
    let results = propeller.solve(None);
    let planes = |propeller: &Propeller| {
        let part = propeller.ask(&results, "solid", json!({})).unwrap();
        let commands = part["commands"].as_array().unwrap().iter();
        let sketches = commands.filter(|it| it["command"] == "sketch.create");
        sketches
            .map(|it| it["params"]["plane"].clone())
            .take(9)
            .collect::<Vec<_>>()
    };
    assert!(planes(&propeller).iter().all(|plane| plane == "XY"));
    propeller.shape.skew = 30.;
    propeller.shape.rake = 10.;
    propeller.check().unwrap();
    for (is_left_handed, side) in [(false, -1.), (true, 1.)] {
        propeller.shape.is_left_handed = is_left_handed;
        let planes = planes(&propeller);
        assert_eq!(planes[0], "XY");
        let at = |side: usize| planes[8]["origin"][side].as_f64().unwrap();
        assert_near(at(0), side * 127. * 30_f64.to_radians().sin(), 1e-6);
        assert_near(at(2), 127. * 30_f64.to_radians().cos(), 1e-6);
        assert_near(at(1), -(117. * 10_f64.to_radians().tan() + 10.), 1e-6);
    }
    let same = propeller.solve(None);
    assert_eq!(same.now.thrust, results.now.thrust);
}

#[test]
fn a_wing_becomes_a_propeller_and_comes_back() {
    let made = |design: &dyn Fn(Value) -> Value, options: Value| -> Value {
        design(json!({ "name": "blade", "options": options }))
    };
    let mut wing = Wing::default();
    wing.aerofoil = Aerofoil::naca(3., 40., 11.);
    let results = wing.solve(None);
    let of_wing = |params: Value| wing.ask(&results, "transfer", params).unwrap();
    let file = made(&of_wing, json!({}));
    assert_eq!(file["files"][0]["name"], "blade.propeller");
    let text = file["files"][0]["text"].as_str().unwrap();
    let propeller: Propeller = serde_json::from_str(text).unwrap();
    propeller.check().unwrap();
    assert_eq!(propeller.shape.diameter, 1500.);
    assert_eq!(propeller.aerofoil, wing.aerofoil);
    assert_eq!(propeller.fluid, wing.fluid);

    let results = propeller.solve(None);
    assert!(results.now.thrust > 0.);
    let of_propeller = |params: Value| propeller.ask(&results, "transfer", params).unwrap();
    let file = made(&of_propeller, json!({}));
    let back: Wing = serde_json::from_str(file["files"][0]["text"].as_str().unwrap()).unwrap();
    back.check().unwrap();
    assert_eq!(back.shape.span, wing.shape.span);
    let is_close = |one: f64, other: f64, share: f64| (one / other - 1.).abs() < share;
    assert!(is_close(back.shape.root, wing.shape.root, 0.02));
    assert!(is_close(back.shape.tip, wing.shape.tip, 0.02));
    assert!(is_close(back.test.speed, wing.test.speed, 0.03));
    // The propeller pulls the fluid along, so its blades meet it more flatly.
    assert!(
        (0. ..wing.test.angle).contains(&back.test.angle),
        "{}",
        back.test.angle
    );

    let file = made(&of_wing, json!({ "blades": "5", "speed": "2" }));
    let text = file["files"][0]["text"].as_str().unwrap();
    let propeller: Propeller = serde_json::from_str(text).unwrap();
    assert_eq!((propeller.shape.blades, propeller.test.speed), (5, 2.));
    let results = wing.solve(None);
    let fast = json!({ "name": "blade", "options": { "speed": "15" } });
    assert!(wing.ask(&results, "transfer", fast).is_err());
}
