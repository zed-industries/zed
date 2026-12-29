//! Designs a propeller for air or water.
//!
//! Each piece of a blade works like a wing that moves forward and around. The
//! vortices behind the propeller turn the flow (blade elements with vortices,
//! as in Drela's QPROP), and the ends of the blades lose lift (Prandtl).

use std::f64::consts::{PI, TAU};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Solid, SolidOption,
    aerofoil::Aerofoil,
    command,
    fluid::Fluid,
    option,
    section::{Polar, Section},
    sketch_section,
    study::{self, COMPARED, Compared, Conditions, Measured, Sweep},
    tunnel::{Tunnel, VIEWS},
};
use crate::{
    Result,
    chart::{Chart, Line, Tone},
    document::{Plots, Subject},
    fields::{Field, Kind, Slider, with_unit},
};

const FLUID: usize = 0;
const AEROFOIL: usize = 1;
const PROPELLER: usize = 2;
const TEST: usize = 3;

const PIECES: usize = 24;
/// Where the wind tunnel looks at the blade, as a share of the radius.
const SHOWN: f64 = 0.75;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Propeller {
    version: u32,
    pub fluid: Fluid,
    pub aerofoil: Aerofoil,
    pub shape: Shape,
    pub test: Test,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) compared: Option<Compared<Propeller>>,
    pub(super) sweep: Sweep,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) plots: Option<Vec<String>>,
    sliders: Vec<Slider>,
}

/// In millimetres.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Shape {
    pub diameter: f64,
    /// How far one turn would move it forward through something solid.
    pub pitch: f64,
    pub blades: usize,
    pub hub: f64,
    pub root: f64,
    pub middle: f64,
    pub tip: f64,
    /// Seen from behind, it turns counterclockwise.
    pub is_left_handed: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Test {
    /// In turns each minute.
    pub turns: f64,
    /// In m/s.
    pub speed: f64,
    pub conditions: Conditions,
    view: usize,
}

impl Default for Propeller {
    fn default() -> Self {
        Self {
            version: 1,
            fluid: Fluid::default(),
            aerofoil: Aerofoil {
                camber: 4.,
                camber_position: 40.,
                thickness: 10.,
                ..Aerofoil::default()
            },
            shape: Shape::default(),
            test: Test::default(),
            compared: None,
            sweep: Sweep {
                to: 20.,
                outcome: 3,
                ..Sweep::default()
            },
            plots: None,
            sliders: Vec::new(),
        }
    }
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            diameter: 254.,
            pitch: 120.,
            blades: 2,
            hub: 20.,
            root: 18.,
            middle: 28.,
            tip: 10.,
            is_left_handed: false,
        }
    }
}

impl Default for Test {
    fn default() -> Self {
        Self {
            turns: 6_000.,
            speed: 8.,
            conditions: Conditions::default(),
            view: 0,
        }
    }
}

/// A piece of a blade, in metres and degrees.
#[derive(Clone, Debug)]
pub struct Piece {
    pub radius: f64,
    pub width: f64,
    pub chord: f64,
    pub angle: f64,
}

pub struct Rotor<'a> {
    pub fluid: &'a Fluid,
    pub conditions: &'a Conditions,
    pub radius: f64,
    pub blades: usize,
    pub pieces: Vec<Piece>,
}

/// The propeller at one speed.
#[derive(Clone, Debug, Default)]
pub struct Flight {
    /// In N and N·m.
    pub thrust: f64,
    pub torque: f64,
    /// For each piece: its radius, thrust for each metre, angle to the flow,
    /// speed of the flow, and lowest pressure coefficient.
    pieces: Vec<[f64; 5]>,
}

pub struct Results {
    propeller: Propeller,
    section: Section,
    pub now: Flight,
    /// By how far it moves for each turn, in diameters.
    flights: Vec<(f64, Flight)>,
    shown_angle: f64,
    shown_reynolds: f64,
    outcomes: Vec<f64>,
    sweep: Option<Chart>,
    compared: Option<(String, Box<Results>)>,
    tunnel: Option<Tunnel>,
}

impl Rotor<'_> {
    /// The polars of the pieces when it turns, in rad/s.
    pub fn polars(&self, section: &Section, turning: f64, speed: f64) -> Vec<Polar> {
        let pieces = self.pieces.iter().map(|piece| {
            let flow = speed.hypot(turning * piece.radius);
            let reynolds = self.fluid.reynolds(flow, piece.chord);
            Polar::new(section, &self.conditions.stream(reynolds, piece.chord))
        });
        pieces.collect()
    }

    pub fn fly(&self, polars: &[Polar], turning: f64, speed: f64) -> Flight {
        let density = self.fluid.density();
        let blades = self.blades as f64;
        let mut flight = Flight::default();
        for (piece, polar) in self.pieces.iter().zip(polars) {
            let around = turning * piece.radius;
            let flow = around.hypot(speed);
            // One angle tells how much the vortices turn the flow.
            let at = |turned: f64| {
                let forward = 0.5 * (speed + flow * turned.sin());
                let across = 0.5 * (around + flow * turned.cos());
                let own = forward.hypot(across);
                let angle = piece.angle - forward.atan2(across).to_degrees();
                let ratio = (piece.radius / self.radius * forward / across.max(1e-9)).max(1e-4);
                let ends = blades / 2. * (1. - piece.radius / self.radius) / ratio;
                let loss = 2. / PI * (-ends).exp().acos();
                let wide = 4. * ratio * self.radius / (PI * blades * piece.radius);
                let vortex = (around - across) * 4. * PI * piece.radius / blades
                    * loss
                    * (1. + wide * wide).sqrt();
                let wanted = 0.5 * own * piece.chord * polar.at(angle).lift;
                (vortex - wanted, [forward, across, own, angle, vortex])
            };
            let free = speed.atan2(around);
            // A piece that brakes turns the flow the other way.
            let (mut low, mut high) = if at(free).0 <= 0. {
                (free, PI / 2.)
            } else {
                (0., free)
            };
            for _ in 0..50 {
                let middle = (low + high) / 2.;
                if at(middle).0 > 0. {
                    high = middle;
                } else {
                    low = middle;
                }
            }
            let [forward, across, own, angle, vortex] = at((low + high) / 2.).1;
            let of_piece = polar.at(angle);
            let drag = 0.5 * own * piece.chord * of_piece.drag;
            let thrust = density * blades * (vortex * across - drag * forward);
            let push_back = density * blades * (vortex * forward + drag * across);
            flight.thrust += thrust * piece.width;
            flight.torque += push_back * piece.radius * piece.width;
            flight
                .pieces
                .push([piece.radius, thrust, angle, own, of_piece.suction]);
        }
        flight
    }
}

impl Shape {
    fn radius(&self) -> f64 {
        self.diameter / 2.
    }

    /// In millimetres, for a share of the radius. A smooth line through the
    /// three given chords.
    fn chord(&self, share: f64) -> f64 {
        let start = self.hub / self.diameter;
        let place = ((share - start) / (1. - start)).clamp(0., 1.);
        let Self {
            root, middle, tip, ..
        } = self;
        let one = root + (middle - root) * smooth((2. * place).min(1.));
        let other = (tip - middle) * smooth((2. * place - 1.).max(0.));
        one + other
    }

    /// In degrees.
    fn angle(&self, share: f64) -> f64 {
        let way = TAU * share * self.radius();
        self.pitch.atan2(way).to_degrees()
    }
}

fn smooth(share: f64) -> f64 {
    share * share * (3. - 2. * share)
}

impl Propeller {
    fn rotor(&self) -> Rotor<'_> {
        let radius = self.shape.radius() / 1e3;
        let start = self.shape.hub / 2e3;
        let edge = |index: usize| {
            let share = (PI * index as f64 / PIECES as f64).cos();
            start + (radius - start) * (1. - share) / 2.
        };
        let pieces = (0..PIECES).map(|index| {
            let (from, to) = (edge(index), edge(index + 1));
            let share = (from + to) / 2. / radius;
            Piece {
                radius: (from + to) / 2.,
                width: to - from,
                chord: self.shape.chord(share) / 1e3,
                angle: self.shape.angle(share),
            }
        });
        Rotor {
            fluid: &self.fluid,
            conditions: &self.test.conditions,
            radius,
            blades: self.shape.blades,
            pieces: pieces.collect(),
        }
    }

    fn turning(&self) -> f64 {
        self.test.turns / 60. * TAU
    }

    /// Thrust and power without units, and the share of the power that moves
    /// it forward.
    fn coefficients(&self, flight: &Flight, advance: f64) -> [f64; 3] {
        let turns = self.test.turns / 60.;
        let diameter = self.shape.diameter / 1e3;
        let density = self.fluid.density();
        let thrust = flight.thrust / (density * turns.powi(2) * diameter.powi(4));
        let power = flight.torque * TAU / (density * turns.powi(2) * diameter.powi(5));
        [thrust, power, advance * thrust / power]
    }

    fn solid(&self, params: &Value) -> Result<Solid> {
        let shape = &self.shape;
        let hub = shape.hub / 2.;
        let root_height = shape.root * shape.angle(shape.hub / shape.diameter).to_radians().sin();
        let height = option(
            params,
            "height",
            (root_height * 1.3).max(shape.hub * 0.4),
            [0.5, shape.diameter],
        )?;
        let hole = option(params, "hole", shape.hub * 0.3, [0.1, shape.hub * 0.9])?;
        let edge = option(
            params,
            "edge",
            (shape.middle * 0.015).max(0.3),
            [0.05, shape.tip * 0.2],
        )?;
        // The blades begin inside the hub, so that they join it all around.
        let reach = (hub * hub - (0.75 * shape.root).powi(2)).max(0.).sqrt();
        let start = (0.9 * reach).max(0.1 * hub);
        let mut commands = Vec::new();
        let mut names = Vec::new();
        let outer = [0., 0.1, 0.25, 0.4, 0.55, 0.7, 0.85, 1.]
            .map(|share| hub + (shape.radius() - hub) * share);
        for (index, place) in [start].into_iter().chain(outer).enumerate() {
            let share = place.max(hub) / shape.radius();
            let chord = shape.chord(share);
            let (sine, cosine) = shape.angle(share).to_radians().sin_cos();
            let side = if shape.is_left_handed { 1. } else { -1. };
            let points = self.aerofoil.outline(60, edge / chord).into_iter();
            let points = points.map(|[x, y]| {
                let (x, y) = ((x - 0.25) * chord, y * chord);
                [side * (x * cosine + y * sine), y * cosine - x * sine]
            });
            let name = format!("Blade {}", index + 1);
            commands.extend(sketch_section(
                &name,
                "XY",
                place,
                &points.collect::<Vec<_>>(),
            )?);
            names.push(json!({ "sketch": name }));
        }
        commands.push(command(
            "solid.loft",
            json!({ "sections": names, "operation": "new_body", "body_name": "Blade" }),
        ));
        if shape.blades > 1 {
            commands.push(command(
                "solid.pattern.circular",
                json!({ "bodies": ["Blade"], "axis": "Y", "count": shape.blades, "join": false }),
            ));
        }
        for (name, radius, length) in [("Hub", hub, height), ("Shaft", hole / 2., 2. * height)] {
            commands.extend([
                command(
                    "sketch.create",
                    json!({ "plane": "XZ", "offset": -length / 2., "name": name }),
                ),
                command(
                    "sketch.circle.center",
                    json!({ "center": [0., 0.], "radius": radius }),
                ),
                command("sketch.finish", json!({})),
                command(
                    "solid.extrude",
                    json!({ "distance": length, "operation": "new_body", "body_name": name }),
                ),
            ]);
        }
        let blades = (1..=shape.blades).map(|blade| match blade {
            1 => "Blade".to_owned(),
            _ => format!("Blade ({blade})"),
        });
        let blades: Vec<_> = blades.collect();
        for (tools, operation) in [(blades, "join"), (vec!["Shaft".into()], "cut")] {
            commands.push(command(
                "solid.combine",
                json!({ "target": "Hub", "tools": tools, "operation": operation }),
            ));
        }
        Ok(Solid {
            commands,
            body: "Hub",
            notes: vec![
                format!(
                    "It turns {} seen from behind, and pushes towards Y.",
                    if shape.is_left_handed {
                        "counterclockwise"
                    } else {
                        "clockwise"
                    }
                ),
                "Its strength is not checked. A blade that breaks at full speed is dangerous."
                    .into(),
                "It is a new part: later changes here do not reach it.".into(),
            ],
            options: vec![
                SolidOption::new("height", "Hub Height (mm)", height),
                SolidOption::new("hole", "Shaft Hole (mm)", hole),
                SolidOption::new("edge", "Trailing Edge (mm)", edge),
            ],
        })
    }
}

const PLOTS: &[(&str, &str)] = &[
    ("efficiency", "Efficiency"),
    ("thrust", "Thrust and Power"),
    ("blades", "Thrust Along the Blades"),
    ("pressure", "Pressure at 75% of the Radius"),
    ("sweep", "Sweep of a Value"),
];
const LAYOUTS: &[(&str, &[&str])] = &[
    ("Everyday", &["efficiency", "thrust", "blades", "pressure"]),
    ("Sweep", &["sweep", "efficiency"]),
];

impl Measured for Propeller {
    const OUTCOMES: &'static [(&'static str, &'static str)] = &[
        ("Thrust", "N"),
        ("Torque", "N·m"),
        ("Power", "W"),
        ("Efficiency", "%"),
        ("Thrust Coefficient", ""),
        ("Power Coefficient", ""),
    ];

    fn outcomes(&self) -> Vec<f64> {
        let section = Section::new(&self.aerofoil);
        let rotor = self.rotor();
        let polars = rotor.polars(&section, self.turning(), self.test.speed);
        self.measure(&rotor.fly(&polars, self.turning(), self.test.speed))
    }

    fn compared(&mut self) -> &mut Option<Compared<Self>> {
        &mut self.compared
    }

    fn sweep(&mut self) -> &mut Sweep {
        &mut self.sweep
    }

    fn import(&mut self, name: &str, text: &str) -> Result<()> {
        self.aerofoil.import(name, text)
    }
}

impl Subject for Propeller {
    const EXTENSION: &'static str = "propeller";

    type Results = Results;

    fn check(&self) -> Result<()> {
        if self.version != 1 {
            return Err("The propeller was saved by a newer version of Zee.".into());
        }
        if self.test.view >= VIEWS.len() {
            return Err("There is no such view of the flow.".into());
        }
        if self.shape.hub > 0.7 * self.shape.diameter {
            return Err("The hub has to be smaller than 70% of the diameter.".into());
        }
        self.aerofoil.check()?;
        study::check_sweep::<Self>(&self.sweep)?;
        super::check_fields(self.clone().fields())?;
        self.compared
            .as_ref()
            .map_or(Ok(()), |compared| compared.design.alone().check())
    }

    fn section_names(&self) -> Vec<&'static str> {
        vec![
            "Fluid",
            "Aerofoil",
            "Propeller",
            "Wind Tunnel",
            "Sweep and Comparison",
        ]
    }

    fn fields(&mut self) -> Vec<Field<'_>> {
        let sweeps = self.shows("sweep").then(|| self.alone());
        let mut fields = self.fluid.fields(FLUID);
        fields.extend(self.aerofoil.fields(AEROFOIL));
        let mut add = |section, row, name, kind| {
            fields.push(Field {
                section,
                row,
                name,
                kind,
            });
        };
        let number = |value, unit, allowed| Kind::Number {
            value,
            unit,
            allowed,
        };
        let Shape {
            diameter,
            pitch,
            blades,
            hub,
            root,
            middle,
            tip,
            is_left_handed,
        } = &mut self.shape;
        let blades = Kind::Whole {
            value: blades,
            allowed: [1, 8],
        };
        let turns = Kind::Choice {
            names: vec!["Clockwise (From Behind)", "Counterclockwise"],
            chosen: usize::from(*is_left_handed),
            choose: Box::new(|index| *is_left_handed = index == 1),
        };
        let size = [0.5, 1e4];
        add(PROPELLER, 0, "Diameter", number(diameter, "mm", [10., 3e4]));
        add(PROPELLER, 1, "Pitch", number(pitch, "mm", [0., 6e4]));
        add(PROPELLER, 2, "Blades", blades);
        add(PROPELLER, 3, "Hub Diameter", number(hub, "mm", [1., 1e4]));
        add(PROPELLER, 4, "Chord at Hub", number(root, "mm", size));
        add(PROPELLER, 5, "Chord in Middle", number(middle, "mm", size));
        add(PROPELLER, 6, "Chord at Tip", number(tip, "mm", size));
        add(PROPELLER, 7, "Turns", turns);
        let Test {
            turns,
            speed,
            conditions,
            view,
        } = &mut self.test;
        add(TEST, 0, "Turning Speed", number(turns, "rpm", [1., 1e5]));
        add(TEST, 1, "Forward Speed", number(speed, "m/s", [0., 300.]));
        let view = Kind::Choice {
            names: VIEWS.to_vec(),
            chosen: *view,
            choose: Box::new(|index| *view = index),
        };
        add(TEST, 2, "Show", view);
        let place = fields.len() - 1;
        fields.splice(place..place, conditions.fields(TEST));
        if let Some(design) = sweeps {
            fields.extend(study::sweep_fields(&design, &mut self.sweep));
        }
        fields
    }

    fn plots() -> Plots {
        Plots {
            all: PLOTS,
            layouts: LAYOUTS,
        }
    }

    fn shown_plots(&mut self) -> &mut Option<Vec<String>> {
        &mut self.plots
    }

    fn sliders(&mut self) -> &mut Vec<Slider> {
        &mut self.sliders
    }

    fn solve(&self, last: Option<Results>) -> Results {
        let (tunnel, compared) = last.map_or((None, None), |last| (last.tunnel, last.compared));
        let compared = self.compared.as_ref().map(|wanted| {
            let results = match compared {
                Some((_, results)) if results.propeller == *wanted.design => results,
                _ => Box::new(wanted.design.analyse(None)),
            };
            (wanted.name.clone(), results)
        });
        let mut results = self.analyse(compared);
        if self.shows("sweep") {
            let compared = self.compared.as_ref();
            let compared = compared.map(|it| (it.name.as_str(), &*it.design));
            results.sweep = Some(study::sweep_chart(self, compared));
        }
        let mut tunnel = tunnel.unwrap_or_else(Tunnel::new);
        let outline = self.aerofoil.outline(120, 0.);
        tunnel.place(&outline, results.shown_angle, results.shown_reynolds);
        results.tunnel = Some(tunnel);
        results
    }

    fn acts() -> &'static [&'static str] {
        study::ACTS
    }

    fn act(&mut self, _: &Results, method: &str, params: Value) -> Result<()> {
        study::act(self, method, params)
    }

    fn charts(results: &Results) -> Vec<Chart> {
        let Results {
            propeller,
            section,
            now,
            flights,
            shown_angle,
            ..
        } = results;
        let advance = propeller.advance();
        let coefficients = flights
            .iter()
            .map(|(ratio, flight)| (*ratio, propeller.coefficients(flight, *ratio)));
        let coefficients: Vec<_> = coefficients.collect();
        let line = |index: usize| {
            let points = coefficients.iter();
            points
                .map(|(ratio, all)| [*ratio, all[index]])
                .collect::<Vec<_>>()
        };
        let useful = line(2)
            .into_iter()
            .filter(|point| point[1] >= 0.)
            .map(|[ratio, share]| [ratio, share * 100.]);
        let own = propeller.coefficients(now, advance);
        let along = now.pieces.iter().map(|piece| [piece[0] * 1e3, piece[1]]);
        let [lower, upper] = section.pressures(*shown_angle);
        let percent = |points: Vec<[f64; 2]>| {
            let points = points.into_iter();
            points.map(|[x, value]| [x * 100., value]).collect()
        };
        let across = ("Advance Ratio", "");
        let efficiency = Chart::new(
            "efficiency",
            "Efficiency",
            across,
            ("Efficiency", "%"),
            vec![Line::new("Efficiency", Tone::Main, useful.collect())],
        );
        let mut charts = vec![
            Chart::new(
                "thrust",
                "Thrust and Power",
                across,
                ("Coefficient", ""),
                vec![
                    Line::new("Thrust", Tone::Main, line(0)),
                    Line::new("Power", Tone::Second, line(1)),
                ],
            )
            .mark("Now", [advance, own[0]]),
            if own[2] >= 0. {
                efficiency.mark("Now", [advance, own[2] * 100.])
            } else {
                efficiency
            },
            Chart::new(
                "blades",
                "Thrust Along the Blades",
                ("Radius", "mm"),
                ("Thrust", "N/m"),
                vec![Line::new("All Blades", Tone::Main, along.collect())],
            ),
            Chart::new(
                "pressure",
                "Pressure at 75% of the Radius",
                ("Chord", "%"),
                ("Pressure Coefficient", ""),
                vec![
                    Line::new("Upper Side", Tone::Main, percent(upper)),
                    Line::new("Lower Side", Tone::Second, percent(lower)),
                ],
            )
            .upside_down(),
        ];
        if let Some((name, compared)) = &results.compared {
            study::compare_charts(&mut charts, Self::charts(compared), name);
        }
        charts.extend(results.sweep.clone());
        charts
    }

    fn readings(results: &Results, section: usize) -> Vec<String> {
        let Results { propeller, now, .. } = results;
        match section {
            FLUID => propeller.fluid.readings(),
            AEROFOIL => propeller.aerofoil.readings(),
            COMPARED => match &results.compared {
                Some((name, other)) => {
                    study::compared_readings::<Self>(&results.outcomes, &other.outcomes, name)
                }
                None => Vec::new(),
            },
            PROPELLER => vec![format!(
                "Blade angle at 75% = {}",
                with_unit(propeller.shape.angle(SHOWN), "°")
            )],
            _ => {
                let power = now.torque * propeller.turning();
                let [_, _, share] = propeller.coefficients(now, propeller.advance());
                let mut readings = vec![
                    format!("Thrust = {}", with_unit(now.thrust, "N")),
                    format!("Torque = {}", with_unit(now.torque, "N·m")),
                    format!("Power = {}", with_unit(power, "W")),
                ];
                if propeller.test.speed > 0. && share > 0. {
                    readings.push(format!("Efficiency = {:.0}%", share * 100.));
                } else if power > 0. {
                    readings.push(format!(
                        "Thrust for each watt = {}",
                        with_unit(now.thrust / power, "N/W")
                    ));
                }
                let tip = propeller.turning() * propeller.shape.radius() / 1e3;
                readings.push(format!("Speed of the tips = {}", with_unit(tip, "m/s")));
                readings.push(format!(
                    "Shown section meets the flow at {:.1}°",
                    results.shown_angle
                ));
                readings
            }
        }
    }

    fn warnings(results: &Results) -> Vec<String> {
        let Results { propeller, now, .. } = results;
        let Propeller {
            fluid, shape, test, ..
        } = propeller;
        let tip = (propeller.turning() * shape.radius() / 1e3).hypot(test.speed);
        let reynolds = fluid.reynolds(tip * SHOWN, shape.chord(SHOWN) / 1e3);
        let mut warnings = fluid.warnings(tip, reynolds, 0.6);
        let boils = |piece: &&[f64; 5]| {
            let limit = fluid.cavitation(piece[3]);
            limit.is_some_and(|limit| -piece[4] > limit)
        };
        if let Some(piece) = now.pieces.iter().find(boils) {
            warnings.push(format!(
                "Water boils on the blades from {:.0}% of the radius (cavitation), which costs thrust and wears them.",
                piece[0] * 1e5 / shape.radius()
            ));
        }
        let working = now.pieces.iter().skip(PIECES / 3);
        if working.clone().filter(|piece| piece[2] > 14.).count() > PIECES / 6 {
            warnings.push(
                "Much of the blades is stalled: less pitch or more forward speed would help."
                    .into(),
            );
        }
        if now.thrust < 0. {
            warnings.push("It brakes: the forward speed is too high for this pitch.".into());
        }
        warnings
    }

    fn picture(&self, results: &mut Results, elapsed: f64) -> Value {
        let Some(tunnel) = &mut results.tunnel else {
            return Value::Null;
        };
        tunnel.run(elapsed);
        tunnel.picture(self.test.view, results.shown_angle)
    }

    fn can_run(&self) -> bool {
        true
    }

    fn ask(&self, _: &Results, method: &str, params: Value) -> Result<Value> {
        match method {
            "solid" => crate::write(self.solid(&params)?),
            _ => Err(format!("There is no command named {method}.")),
        }
    }
}

impl Propeller {
    fn analyse(&self, compared: Option<(String, Box<Results>)>) -> Results {
        let section = Section::new(&self.aerofoil);
        let rotor = self.rotor();
        let (turning, speed) = (self.turning(), self.test.speed);
        let polars = rotor.polars(&section, turning, speed);
        let now = rotor.fly(&polars, turning, speed);
        let diameter = self.shape.diameter / 1e3;
        let advance = |speed: f64| speed / (self.test.turns / 60. * diameter);
        // Up to where it no longer pushes.
        let most = (1.6 * self.shape.pitch / self.shape.diameter).max(0.4);
        let mut flights = Vec::new();
        for index in 0..=40 {
            let ratio = most * f64::from(index) / 40.;
            let flight = rotor.fly(&polars, turning, ratio * self.test.turns / 60. * diameter);
            let is_last = flight.thrust < 0.;
            flights.push((ratio, flight));
            if is_last && ratio > advance(speed) {
                break;
            }
        }
        let shown = rotor
            .pieces
            .iter()
            .zip(&now.pieces)
            .min_by(|(one, _), (other, _)| {
                let far = |piece: &Piece| (piece.radius / rotor.radius - SHOWN).abs();
                far(one).total_cmp(&far(other))
            });
        let (shown_angle, reynolds) = shown.map_or((0., 1e4), |(piece, flight)| {
            (flight[2], self.fluid.reynolds(flight[3], piece.chord))
        });
        Results {
            propeller: self.clone(),
            outcomes: self.measure(&now),
            section,
            now,
            flights,
            shown_angle,
            shown_reynolds: reynolds,
            sweep: None,
            compared,
            tunnel: None,
        }
    }

    fn measure(&self, flight: &Flight) -> Vec<f64> {
        let [thrust, power, share] = self.coefficients(flight, self.advance());
        vec![
            flight.thrust,
            flight.torque,
            flight.torque * self.turning(),
            // A propeller that brakes or stands still moves nothing forward.
            if share > 0. { share * 100. } else { f64::NAN },
            thrust,
            power,
        ]
    }

    fn shows(&self, plot: &str) -> bool {
        let plots = self.plots.as_ref();
        plots.is_some_and(|plots| plots.iter().any(|it| it == plot))
    }

    /// How far it moves for each turn, in diameters.
    fn advance(&self) -> f64 {
        self.test.speed / (self.test.turns / 60. * self.shape.diameter / 1e3)
    }
}
