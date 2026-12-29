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
    study::{self, COMPARED, Compared, Conditions, Measured, Sweep},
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
    pub(super) compared: Option<Compared<Wing>>,
    pub(super) sweep: Sweep,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) plots: Option<Vec<String>>,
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
    pub given: Given,
    /// In m/s.
    pub speed: f64,
    /// For the mean chord.
    pub reynolds: f64,
    pub mach: f64,
    /// In degrees.
    pub angle: f64,
    /// In kg.
    pub weight: Option<f64>,
    /// The centre of gravity, in metres behind the nose at the root.
    pub centre: Option<f64>,
    pub conditions: Conditions,
    view: usize,
}

/// Which number sets how fast the fluid flows.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Given {
    #[default]
    Speed,
    Reynolds,
    Mach,
}

impl Default for Wing {
    fn default() -> Self {
        Self {
            version: 1,
            fluid: Fluid::default(),
            aerofoil: Aerofoil::default(),
            shape: Shape::default(),
            test: Test::default(),
            compared: None,
            sweep: Sweep::default(),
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
            given: Given::Speed,
            speed: 15.,
            reynolds: 250_000.,
            mach: 0.05,
            angle: 4.,
            weight: None,
            centre: None,
            conditions: Conditions::default(),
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
    /// Around a quarter of the mean chord. Positive lifts the nose.
    pub moment: f64,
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
    outcomes: Vec<f64>,
    sweep: Option<Chart>,
    compared: Option<(String, Box<Results>)>,
    tunnel: Option<Tunnel>,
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

    /// How far a quarter of the mean chord is behind the nose at the root.
    fn reference(&self) -> f64 {
        let Shape {
            span,
            root,
            tip,
            sweep,
            ..
        } = self.shape;
        let along = span / 6. * (root + 2. * tip) / (root + tip);
        root / 4. + along * sweep.to_radians().tan()
    }

    /// In m/s.
    pub fn speed(&self) -> f64 {
        match self.test.given {
            Given::Speed => self.test.speed,
            Given::Reynolds => self.test.reynolds / self.fluid.reynolds(1., self.mean_chord()),
            Given::Mach => self.test.mach * self.fluid.speed_of_sound().unwrap_or(f64::NAN),
        }
    }

    fn push(&self) -> f64 {
        0.5 * self.fluid.density() * self.speed().powi(2)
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
                moment: one.moment + (other.moment - one.moment) * part,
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
        let (mean, reference) = (self.mean_chord(), self.reference());
        let mut flight = Flight::default();
        for (index, place) in middles.iter().enumerate() {
            let width = edges[index + 1] - edges[index];
            let own = angle + twist * share(*place) - turned[index].atan().to_degrees();
            let lift = 2. * vortices[index] * width / area;
            flight.lift += lift;
            flight.induced += lift * turned[index];
            let of_section = section(*place, own);
            flight.drag += of_section.drag * chord(*place) * width / area;
            let ahead = reference - root / 4. - place.abs() * sweep.to_radians().tan();
            let own_moment = of_section.moment * across * across * chord(*place);
            flight.moment += (own_moment * chord(*place) * width / area + lift * ahead) / mean;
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
    ("moment", "Pitching Moment"),
    ("transition", "Where the Flow Becomes Turbulent"),
    ("sweep", "Sweep of a Value"),
];
const LAYOUTS: &[(&str, &[&str])] = &[
    ("Everyday", &["lift", "polar", "pressure", "span"]),
    ("Balance", &["lift", "moment"]),
    ("Surface", &["polar", "pressure", "transition"]),
    ("Sweep", &["sweep", "polar"]),
];

impl Measured for Wing {
    const OUTCOMES: &'static [(&'static str, &'static str)] = &[
        ("Lift", "N"),
        ("Drag", "N"),
        ("Lift for Each Drag", ""),
        ("Lift Coefficient", ""),
        ("Drag Coefficient", ""),
        ("Pitching Moment Coefficient", ""),
        ("Neutral Point", "m"),
    ];

    fn outcomes(&self) -> Vec<f64> {
        let polars = self.polars(&Section::new(&self.aerofoil));
        let now = self.fly(&polars, self.test.angle);
        let [low, high] = [-2., 2.].map(|angle| self.fly(&polars, angle));
        self.measure(&now, [&low, &high])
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

impl Wing {
    fn polars(&self, section: &Section) -> [Polar; 3] {
        let Shape { root, tip, .. } = self.shape;
        [root, (root + tip) / 2., tip].map(|chord| {
            let reynolds = self.fluid.reynolds(self.speed(), chord);
            Polar::new(section, &self.test.conditions.stream(reynolds, chord))
        })
    }

    /// Where more lift acts when the angle grows, behind the nose at the root.
    fn neutral_point(&self, [low, high]: [&Flight; 2]) -> f64 {
        let slope = (high.moment - low.moment) / (high.lift - low.lift);
        self.reference() - slope * self.mean_chord()
    }

    fn measure(&self, now: &Flight, flat: [&Flight; 2]) -> Vec<f64> {
        let push = self.push() * self.area();
        vec![
            now.lift * push,
            now.drag * push,
            now.lift / now.drag,
            now.lift,
            now.drag,
            now.moment,
            self.neutral_point(flat),
        ]
    }

    /// The moment around the centre of gravity, or around a quarter of the mean
    /// chord without one.
    fn moment(&self, flight: &Flight) -> f64 {
        let behind = self
            .test
            .centre
            .map_or(0., |centre| centre - self.reference());
        flight.moment + flight.lift * behind / self.mean_chord()
    }

    fn analyse(&self, compared: Option<(String, Box<Results>)>) -> Results {
        let section = Section::new(&self.aerofoil);
        let polars = self.polars(&section);
        let flights = (FIRST_ANGLE..=LAST_ANGLE).step_by(2).map(f64::from);
        let flights: Vec<_> = flights
            .map(|angle| (angle, self.fly(&polars, angle)))
            .collect();
        let now = self.fly(&polars, self.test.angle);
        let at = |angle: i32| &flights[((angle - FIRST_ANGLE) / 2) as usize].1;
        let outcomes = self.measure(&now, [at(-2), at(2)]);
        Results {
            wing: self.clone(),
            section,
            polars,
            now,
            flights,
            outcomes,
            sweep: None,
            compared,
            tunnel: None,
        }
    }

    fn shows(&self, plot: &str) -> bool {
        let plots = self.plots.as_ref();
        plots.is_some_and(|plots| plots.iter().any(|it| it == plot))
    }
}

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
        self.aerofoil.check()?;
        study::check_sweep::<Self>(&self.sweep)?;
        // A file can hold anything, and no value may stop the methods.
        super::check_fields(self.clone().fields())?;
        let speed = self.speed();
        if speed.is_nan() {
            return Err("Type the speed of sound of this fluid first.".into());
        }
        if !(1e-3..=1e3).contains(&speed) {
            return Err(format!(
                "That needs a speed of {}, which is not possible here.",
                with_unit(speed, "m/s")
            ));
        }
        self.compared
            .as_ref()
            .map_or(Ok(()), |compared| compared.design.alone().check())
    }

    fn section_names(&self) -> Vec<&'static str> {
        vec![
            "Fluid",
            "Aerofoil",
            "Wing",
            "Wind Tunnel",
            "Sweep and Comparison",
        ]
    }

    fn fields(&mut self) -> Vec<Field<'_>> {
        let sweeps = self.shows("sweep").then(|| self.alone());
        let speed = self.speed();
        let start = [
            speed,
            self.fluid.reynolds(speed, self.mean_chord()),
            speed / self.fluid.speed_of_sound().unwrap_or(f64::NAN),
        ]
        .map(|value| rounded(value).parse().unwrap_or(value));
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
        let given = test.given;
        let (speed, reynolds, mach) = (&mut test.speed, &mut test.reynolds, &mut test.mach);
        // Another kind of number starts at the same speed.
        let (own, others): (&mut f64, [&mut f64; 2]) = match given {
            Given::Speed => (speed, [reynolds, mach]),
            Given::Reynolds => (reynolds, [speed, mach]),
            Given::Mach => (mach, [speed, reynolds]),
        };
        match given {
            Given::Speed => add(TEST, 0, "Speed", own, "m/s", [0.01, 340.]),
            Given::Reynolds => add(TEST, 5, "Reynolds Number", own, "", [100., 1e9]),
            Given::Mach => add(TEST, 6, "Mach Number", own, "", [1e-6, 1.]),
        }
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
        let chosen = &mut test.given;
        fields.insert(
            fields.len() - 3,
            Field {
                section: TEST,
                row: 4,
                name: "Given As",
                kind: Kind::Choice {
                    names: vec!["Speed", "Reynolds Number", "Mach Number"],
                    chosen: given as usize,
                    choose: Box::new(move |index| {
                        let all = [Given::Speed, Given::Reynolds, Given::Mach];
                        *chosen = all[index];
                        let kept = all.into_iter().filter(|other| *other != given);
                        for (other, value) in kept.zip(others) {
                            let start = start[other as usize];
                            if other == *chosen && start.is_finite() {
                                *value = start;
                            }
                        }
                    }),
                },
            },
        );
        fields.push(Field {
            section: TEST,
            row: 9,
            name: "Centre of Gravity",
            kind: Kind::Optional {
                value: &mut test.centre,
                unit: "m",
                allowed: [-200., 200.],
                none: "Any",
            },
        });
        fields.extend(test.conditions.fields(TEST));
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
                Some((_, results)) if results.wing == *wanted.design => results,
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
        let reynolds = self.fluid.reynolds(self.speed(), self.shape.root);
        tunnel.place(&self.aerofoil.outline(120, 0.), self.test.angle, reynolds);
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
        let moments = flights.iter();
        let moments = moments.map(|(angle, flight)| [*angle, wing.moment(flight)]);
        let transition = |side: usize| {
            let angles = (FIRST_ANGLE..=LAST_ANGLE).map(f64::from);
            angles
                .map(|angle| [angle, polars[0].at(angle).transition[side] * 100.])
                .collect()
        };
        let mut charts = vec![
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
            Chart::new(
                "moment",
                if wing.test.centre.is_some() {
                    "Pitching Moment Around the Centre of Gravity"
                } else {
                    "Pitching Moment Around a Quarter of the Chord"
                },
                ("Angle", "°"),
                ("Moment Coefficient", ""),
                vec![Line::new("Wing", Tone::Main, moments.collect())],
            )
            .mark("Now", [angle, wing.moment(now)]),
            Chart::new(
                "transition",
                "Where the Flow Becomes Turbulent",
                ("Angle", "°"),
                ("Chord", "%"),
                vec![
                    Line::new("Upper Side", Tone::Main, transition(0)),
                    Line::new("Lower Side", Tone::Second, transition(1)),
                ],
            ),
        ];
        if let Some((name, compared)) = &results.compared {
            study::compare_charts(&mut charts, Self::charts(compared), name);
        }
        charts.extend(results.sweep.clone());
        charts
    }

    fn readings(results: &Results, section: usize) -> Vec<String> {
        let Results { wing, now, .. } = results;
        let speed = wing.speed();
        let reynolds = wing.fluid.reynolds(speed, wing.mean_chord());
        match section {
            FLUID => wing.fluid.readings(),
            AEROFOIL => {
                let (angle, most) = results.polars[0].most();
                let mut readings = wing.aerofoil.readings();
                readings.push(format!("Most lift: {} at about {angle:.0}°", rounded(most)));
                readings
            }
            WING => vec![
                format!("Area = {}", with_unit(wing.area(), "m²")),
                format!("Aspect ratio = {}", rounded(wing.aspect())),
                format!("Mean chord = {}", with_unit(wing.mean_chord(), "m")),
            ],
            COMPARED => match &results.compared {
                Some((name, other)) => {
                    study::compared_readings::<Self>(&results.outcomes, &other.outcomes, name)
                }
                None => Vec::new(),
            },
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
                if wing.test.given != Given::Speed {
                    readings.push(format!("Speed = {}", with_unit(speed, "m/s")));
                }
                readings.extend(results.balance());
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
        let speed = wing.speed();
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
        if results.margin().is_some_and(|margin| margin < 0.) {
            warnings.push(
                "The centre of gravity is behind the neutral point, so the wing turns over by itself without a tail or a controller."
                    .into(),
            );
        }
        warnings
    }

    fn picture(&self, results: &mut Results, elapsed: f64) -> Value {
        let Some(tunnel) = &mut results.tunnel else {
            return Value::Null;
        };
        tunnel.run(elapsed);
        tunnel.picture(self.test.view, self.test.angle)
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
    fn neutral_point(&self) -> f64 {
        self.outcomes.last().copied().unwrap_or(f64::NAN)
    }

    /// How far the neutral point is behind the centre of gravity, as a share of
    /// the mean chord.
    fn margin(&self) -> Option<f64> {
        let centre = self.wing.test.centre?;
        Some((self.neutral_point() - centre) / self.wing.mean_chord())
    }

    fn balance(&self) -> Vec<String> {
        let Self { wing, now, .. } = self;
        let around = match wing.test.centre {
            Some(_) => "the centre of gravity",
            None => "a quarter of the mean chord",
        };
        let moment = wing.moment(now) * wing.push() * wing.area() * wing.mean_chord();
        let mut readings = vec![
            format!("Moment around {around} = {}", with_unit(moment, "N·m")),
            format!(
                "Neutral point = {} behind the nose at the root",
                with_unit(self.neutral_point(), "m")
            ),
        ];
        // Without lift, the pressure has no centre.
        if now.lift.abs() > 0.05 {
            let centre = wing.reference() - now.moment / now.lift * wing.mean_chord();
            readings.push(format!(
                "Centre of pressure = {} behind it",
                with_unit(centre, "m")
            ));
        }
        if let Some(margin) = self.margin() {
            readings.push(format!("Static margin = {:.1}%", margin * 100.));
        }
        readings
    }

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
