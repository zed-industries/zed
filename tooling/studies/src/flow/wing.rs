//! Designs a wing: its section, its shape from above, and how it flies.
//!
//! The section gives lift and drag for each piece of the span. The vortices
//! behind the wing turn the flow down, which changes the angle at each piece
//! (Prandtl's lifting line, solved with sections that can stall).

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Solid, SolidOption,
    aerofoil::Aerofoil,
    command,
    fluid::Fluid,
    option,
    section::{Coefficients, Polar, Section},
    sketch_section,
    tunnel::{Tunnel, VIEWS},
};
use crate::{
    Result,
    chart::{Chart, Line, Tone},
    document::{Plots, Subject},
    fields::{Field, Kind, Slider, rounded, with_unit},
};

const FLUID: usize = 0;
const AEROFOIL: usize = 1;
const WING: usize = 2;
const TEST: usize = 3;

const PIECES: usize = 40;
const GRAVITY: f64 = 9.81;
const FIRST_ANGLE: i32 = -8;
const LAST_ANGLE: i32 = 22;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Wing {
    version: u32,
    pub fluid: Fluid,
    pub aerofoil: Aerofoil,
    pub shape: Shape,
    pub test: Test,
    #[serde(skip_serializing_if = "Option::is_none")]
    plots: Option<Vec<String>>,
    sliders: Vec<Slider>,
}

/// In metres and degrees.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Shape {
    pub span: f64,
    pub root: f64,
    pub tip: f64,
    /// Of the line at a quarter of the chord.
    pub sweep: f64,
    /// How much the tip is turned up against the root.
    pub twist: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Test {
    /// In m/s.
    pub speed: f64,
    /// In degrees.
    pub angle: f64,
    /// In kg.
    pub weight: Option<f64>,
    view: usize,
}

impl Default for Wing {
    fn default() -> Self {
        Self {
            version: 1,
            fluid: Fluid::default(),
            aerofoil: Aerofoil::default(),
            shape: Shape::default(),
            test: Test::default(),
            plots: None,
            sliders: Vec::new(),
        }
    }
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            span: 1.5,
            root: 0.25,
            tip: 0.18,
            sweep: 0.,
            twist: -1.,
        }
    }
}

impl Default for Test {
    fn default() -> Self {
        Self {
            speed: 15.,
            angle: 4.,
            weight: None,
            view: 0,
        }
    }
}

/// The wing at one angle.
#[derive(Clone, Debug, Default)]
pub struct Flight {
    pub lift: f64,
    pub drag: f64,
    pub induced: f64,
    /// For each piece: its place, its lift, and the angle at which it meets
    /// the flow.
    pub(super) pieces: Vec<[f64; 3]>,
}

pub struct Results {
    wing: Wing,
    section: Section,
    pub(super) polars: [Polar; 3],
    pub now: Flight,
    pub flights: Vec<(f64, Flight)>,
    tunnel: Tunnel,
}

impl Wing {
    pub fn area(&self) -> f64 {
        self.shape.span * (self.shape.root + self.shape.tip) / 2.
    }

    pub fn aspect(&self) -> f64 {
        self.shape.span * self.shape.span / self.area()
    }

    /// The chord whose moment stands for the whole wing.
    fn mean_chord(&self) -> f64 {
        let Shape { root, tip, .. } = self.shape;
        2. / 3. * (root + tip - root * tip / (root + tip))
    }

    fn push(&self) -> f64 {
        0.5 * self.fluid.density() * self.test.speed.powi(2)
    }

    pub fn fly(&self, polars: &[Polar; 3], angle: f64) -> Flight {
        let Shape {
            span,
            root,
            tip,
            sweep,
            twist,
        } = self.shape;
        let half = span / 2.;
        let edges: Vec<_> = (0..=PIECES)
            .map(|index| -half * (PI * index as f64 / PIECES as f64).cos())
            .collect();
        let middles: Vec<_> = (0..PIECES)
            .map(|index| -half * (PI * (index as f64 + 0.5) / PIECES as f64).cos())
            .collect();
        let share = |place: f64| place.abs() / half;
        let chord = |place: f64| root + (tip - root) * share(place);
        let across = sweep.to_radians().cos();
        // Only the flow across a swept wing makes pressure.
        let section = |place: f64, angle: f64| {
            let between = 2. * share(place);
            let index = (between as usize).min(1);
            let part = between - index as f64;
            let [one, other] = [index, index + 1].map(|index| polars[index].at(angle / across));
            Coefficients {
                lift: (one.lift + (other.lift - one.lift) * part) * across * across,
                drag: one.drag + (other.drag - one.drag) * part,
                ..one
            }
        };
        // In shares of the speed.
        let mut vortices = vec![0.; PIECES];
        let mut turned = vec![0.; PIECES];
        let influence: Vec<Vec<f64>> = middles
            .iter()
            .map(|place| {
                let pairs = edges.windows(2);
                let pairs = pairs.map(|pair| 1. / (place - pair[0]) + 1. / (pair[1] - place));
                pairs.map(|sum| sum / (4. * PI)).collect()
            })
            .collect();
        for _ in 0..600 {
            let mut change = 0_f64;
            for (index, place) in middles.iter().enumerate() {
                let turned = crate::numbers::dot(&influence[index], &vortices);
                let own = angle + twist * share(*place) - turned.atan().to_degrees();
                let wanted = 0.5 * chord(*place) * section(*place, own).lift;
                // The narrow pieces at the tips turn their own flow so much
                // that a full step would overshoot.
                let own_turn = 1. + PI * chord(*place) * influence[index][index];
                let step = 0.4 * (wanted - vortices[index]) / own_turn;
                vortices[index] += step;
                change = change.max(step.abs());
            }
            if change < 1e-8 * root {
                break;
            }
        }
        for (row, factors) in influence.iter().enumerate() {
            turned[row] = crate::numbers::dot(factors, &vortices);
        }
        let area = self.area();
        let mut flight = Flight::default();
        for (index, place) in middles.iter().enumerate() {
            let width = edges[index + 1] - edges[index];
            let own = angle + twist * share(*place) - turned[index].atan().to_degrees();
            let lift = 2. * vortices[index] * width / area;
            flight.lift += lift;
            flight.induced += lift * turned[index];
            flight.drag += section(*place, own).drag * chord(*place) * width / area;
            let own_lift = 2. * vortices[index] / chord(*place);
            flight.pieces.push([*place, own_lift, own]);
        }
        flight.drag += flight.induced;
        flight
    }

    /// Where the wing is about to stall, as a share of the half span.
    pub(super) fn stalled(&self, polars: &[Polar; 3], flight: &Flight) -> Option<f64> {
        let across = self.shape.sweep.to_radians().cos();
        let (highest, _) = polars[2].most();
        let highest = highest.min(polars[0].most().0) * across;
        let is_stalled = |piece: &&[f64; 3]| piece[2] > highest;
        let first = flight.pieces.iter().filter(is_stalled);
        first
            .map(|piece| piece[0].abs() / self.shape.span * 2.)
            .min_by(f64::total_cmp)
    }

    fn solid(&self, params: &Value) -> Result<Solid> {
        let Shape {
            span,
            root,
            tip,
            sweep,
            twist,
        } = self.shape;
        let suggested = (root * 1e3 * 0.004).max(0.4);
        let edge = option(params, "edge", suggested, [0.05, root * 1e3 * 0.05])?;
        let mut commands = Vec::new();
        for (name, share) in [("Root", 0.), ("Tip", 1.)] {
            let chord = (root + (tip - root) * share) * 1e3;
            let place = share * span / 2. * 1e3;
            let back = place * sweep.to_radians().tan();
            let (sine, cosine) = (twist * share).to_radians().sin_cos();
            let points = self.aerofoil.outline(80, edge / chord).into_iter();
            let points = points.map(|[x, y]| {
                let (x, y) = ((x - 0.25) * chord, y * chord);
                [back + x * cosine + y * sine, y * cosine - x * sine]
            });
            commands.extend(sketch_section(
                name,
                "XY",
                place,
                &points.collect::<Vec<_>>(),
            )?);
        }
        commands.push(command(
            "solid.loft",
            json!({
                "sections": [{ "sketch": "Root" }, { "sketch": "Tip" }],
                "operation": "new_body",
                "body_name": "Wing",
            }),
        ));
        commands.push(command(
            "solid.mirror",
            json!({ "bodies": ["Wing"], "plane": "XY", "combine": true }),
        ));
        Ok(Solid {
            commands,
            body: "Wing",
            notes: vec![
                "The wing is solid. Use Shell or cut pockets to make it lighter.".into(),
                "The span runs along Z, and up is Y.".into(),
                "It is a new part: later changes here do not reach it.".into(),
            ],
            options: vec![SolidOption::new("edge", "Trailing Edge (mm)", edge)],
        })
    }
}

const PLOTS: &[(&str, &str)] = &[
    ("lift", "Lift"),
    ("polar", "Lift and Drag"),
    ("pressure", "Pressure at the Root"),
    ("span", "Lift Along the Span"),
];
const LAYOUTS: &[(&str, &[&str])] = &[("Everyday", &["lift", "polar", "pressure", "span"])];

impl Subject for Wing {
    const EXTENSION: &'static str = "wing";

    type Results = Results;

    fn check(&self) -> Result<()> {
        if self.version != 1 {
            return Err("The wing was saved by a newer version of Zee.".into());
        }
        if self.test.view >= VIEWS.len() {
            return Err("There is no such view of the flow.".into());
        }
        // A file can hold anything, and no value may stop the methods.
        super::check_fields(self.clone().fields())
    }

    fn section_names(&self) -> Vec<&'static str> {
        vec!["Fluid", "Aerofoil", "Wing", "Wind Tunnel"]
    }

    fn fields(&mut self) -> Vec<Field<'_>> {
        let mut fields = self.fluid.fields(FLUID);
        fields.extend(self.aerofoil.fields(AEROFOIL));
        let mut add = |section, row, name, value, unit, allowed| {
            fields.push(Field {
                section,
                row,
                name,
                kind: Kind::Number {
                    value,
                    unit,
                    allowed,
                },
            });
        };
        let shape = &mut self.shape;
        add(WING, 0, "Span", &mut shape.span, "m", [0.02, 200.]);
        add(WING, 1, "Chord at Root", &mut shape.root, "m", [0.005, 50.]);
        add(WING, 2, "Chord at Tip", &mut shape.tip, "m", [0.005, 50.]);
        add(WING, 3, "Sweep", &mut shape.sweep, "°", [-40., 40.]);
        add(WING, 4, "Twist at Tip", &mut shape.twist, "°", [-15., 15.]);
        let test = &mut self.test;
        add(TEST, 0, "Speed", &mut test.speed, "m/s", [0.01, 340.]);
        add(TEST, 1, "Angle", &mut test.angle, "°", [-10., 25.]);
        fields.push(Field {
            section: TEST,
            row: 2,
            name: "Weight to Carry",
            kind: Kind::Optional {
                value: &mut test.weight,
                unit: "kg",
                allowed: [1e-4, 1e7],
                none: "Any",
            },
        });
        let view = &mut test.view;
        fields.push(Field {
            section: TEST,
            row: 3,
            name: "Show",
            kind: Kind::Choice {
                names: VIEWS.to_vec(),
                chosen: *view,
                choose: Box::new(|index| *view = index),
            },
        });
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
        let section = Section::new(&self.aerofoil);
        let Shape { root, tip, .. } = self.shape;
        let polars = [root, (root + tip) / 2., tip].map(|chord| {
            let reynolds = self.fluid.reynolds(self.test.speed, chord);
            Polar::new(&section, reynolds.max(1e4))
        });
        let flights = (FIRST_ANGLE..=LAST_ANGLE).step_by(2).map(f64::from);
        let flights = flights.map(|angle| (angle, self.fly(&polars, angle)));
        let mut tunnel = last.map_or_else(Tunnel::new, |last| last.tunnel);
        let reynolds = self.fluid.reynolds(self.test.speed, root);
        tunnel.place(&self.aerofoil.outline(120, 0.), self.test.angle, reynolds);
        Results {
            wing: self.clone(),
            now: self.fly(&polars, self.test.angle),
            flights: flights.collect(),
            section,
            polars,
            tunnel,
        }
    }

    fn charts(results: &Results) -> Vec<Chart> {
        let Results {
            wing,
            section,
            polars,
            now,
            flights,
            ..
        } = results;
        let angle = wing.test.angle;
        let of_section = (FIRST_ANGLE..=LAST_ANGLE).map(f64::from);
        let of_section = of_section.map(|angle| [angle, polars[0].at(angle).lift]);
        let lift = flights.iter().map(|(angle, flight)| [*angle, flight.lift]);
        let polar = flights.iter().map(|(_, flight)| [flight.drag, flight.lift]);
        let root = now.pieces.get(PIECES / 2).map_or(angle, |piece| piece[2]);
        let [lower, upper] = section.pressures(root);
        let percent = |points: Vec<[f64; 2]>| {
            let points = points.into_iter();
            points.map(|[x, value]| [x * 100., value]).collect()
        };
        let along = now.pieces.iter().map(|[place, lift, _]| [*place, *lift]);
        let coefficient = ("Lift Coefficient", "");
        vec![
            Chart::new(
                "lift",
                "Lift",
                ("Angle", "°"),
                coefficient,
                vec![
                    Line::new("Wing", Tone::Main, lift.collect()),
                    Line::new("Section Alone", Tone::Muted, of_section.collect()),
                ],
            )
            .mark("Now", [angle, now.lift]),
            Chart::new(
                "polar",
                "Lift and Drag",
                ("Drag Coefficient", ""),
                coefficient,
                vec![Line::new("Wing", Tone::Main, polar.collect())],
            )
            .mark("Now", [now.drag, now.lift]),
            Chart::new(
                "pressure",
                "Pressure at the Root",
                ("Chord", "%"),
                ("Pressure Coefficient", ""),
                vec![
                    Line::new("Upper Side", Tone::Main, percent(upper)),
                    Line::new("Lower Side", Tone::Second, percent(lower)),
                ],
            )
            .upside_down(),
            Chart::new(
                "span",
                "Lift Along the Span",
                ("Place", "m"),
                coefficient,
                vec![Line::new("Wing", Tone::Main, along.collect())],
            ),
        ]
    }

    fn readings(results: &Results, section: usize) -> Vec<String> {
        let Results { wing, now, .. } = results;
        let speed = wing.test.speed;
        let reynolds = wing.fluid.reynolds(speed, wing.mean_chord());
        match section {
            FLUID => wing.fluid.readings(),
            AEROFOIL => {
                let (angle, most) = results.polars[0].most();
                vec![
                    wing.aerofoil.name(),
                    format!("Most lift: {} at about {angle:.0}°", rounded(most)),
                ]
            }
            WING => vec![
                format!("Area = {}", with_unit(wing.area(), "m²")),
                format!("Aspect ratio = {}", rounded(wing.aspect())),
            ],
            _ => {
                let push = wing.push() * wing.area();
                let (lift, drag) = (now.lift * push, now.drag * push);
                let mut readings = vec![
                    format!(
                        "Lift = {} ({})",
                        with_unit(lift, "N"),
                        with_unit(lift / GRAVITY, "kg")
                    ),
                    format!("Drag = {}", with_unit(drag, "N")),
                    format!("Lift for each drag = {}", rounded(now.lift / now.drag)),
                    format!("Reynolds number = {}", rounded(reynolds)),
                ];
                if let Some(weight) = wing.test.weight {
                    readings.extend(results.carrying(weight * GRAVITY));
                }
                readings
            }
        }
    }

    fn warnings(results: &Results) -> Vec<String> {
        let Results {
            wing, now, polars, ..
        } = results;
        let speed = wing.test.speed;
        let smallest = wing.shape.root.min(wing.shape.tip);
        let mut warnings = wing
            .fluid
            .warnings(speed, wing.fluid.reynolds(speed, smallest), 0.3);
        if let Some(share) = wing.stalled(polars, now) {
            warnings.push(format!(
                "The wing stalls from {:.0}% of the half span. Numbers beyond the stall are rough.",
                share * 100.
            ));
        }
        if wing.shape.sweep.abs() > 20. || wing.aspect() < 4. {
            warnings.push(
                "This method is for long wings with little sweep, so expect larger errors.".into(),
            );
        }
        let suction = now
            .pieces
            .iter()
            .map(|piece| polars[0].at(piece[2]).suction);
        let suction = suction.fold(0., f64::min);
        if let Some(limit) = wing.fluid.cavitation(speed)
            && -suction > limit
        {
            warnings.push(
                "The pressure falls so low that water boils on the wing (cavitation).".into(),
            );
        }
        warnings
    }

    fn picture(&self, results: &mut Results, elapsed: f64) -> Value {
        results.tunnel.run(elapsed);
        results.tunnel.picture(self.test.view, self.test.angle)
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

impl Results {
    /// How the wing carries a weight, in newtons.
    fn carrying(&self, weight: f64) -> Vec<String> {
        let wing = &self.wing;
        let needed = weight / (wing.push() * wing.area());
        let found = self.flights.windows(2).find_map(|pair| {
            let [(angle, one), (next, other)] = pair else {
                return None;
            };
            let is_between = one.lift <= needed && needed < other.lift;
            let share = (needed - one.lift) / (other.lift - one.lift);
            is_between.then(|| angle + (next - angle) * share)
        });
        let most = self.flights.iter().map(|(_, flight)| flight.lift);
        let most = most.fold(0., f64::max);
        let slowest = (2. * weight / (wing.fluid.density() * wing.area() * most)).sqrt();
        vec![
            found.map_or("Too slow to carry the weight".into(), |angle| {
                format!("Carries it at {angle:.1}°")
            }),
            format!("Slowest speed ≈ {}", with_unit(slowest, "m/s")),
        ]
    }
}
