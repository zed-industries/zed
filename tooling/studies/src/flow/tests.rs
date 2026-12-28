use std::f64::consts::{PI, TAU};

use serde_json::json;

use super::{
    aerofoil::Aerofoil,
    fluid::{Fluid, FluidKind},
    propeller::{Piece, Propeller, Rotor},
    section::{Polar, Section},
    tunnel::Tunnel,
    wing::Wing,
};
use crate::document::Subject;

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
        let polar = Polar::new(&section, 3e6);
        assert_near(polar.zero(), zero, 0.35);
        let slope = (polar.at(4.).lift - polar.at(0.).lift) / 4.;
        assert_near(slope, 0.107, 0.005);
        assert_near(polar.at(0.).drag, 0.0062, 0.0008);
        assert_near(polar.at(0.).moment, moment, 0.015);
        assert_near(polar.most().1, most, 0.18 * most);
        // Slower or smaller sections stall earlier and drag more.
        let small = Polar::new(&section, 1e5);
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
        wing.fluid.reynolds(wing.test.speed, wing.shape.root),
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
    let rotor = Rotor {
        fluid: &fluid,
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
