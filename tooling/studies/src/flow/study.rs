//! What wings and propellers have in common: designs to compare with, one value
//! that sweeps through a range, and aerofoils from files.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{section::Stream, space::Look};
use crate::{
    Result,
    chart::{Chart, Line, Tone},
    document::Subject,
    fields::{Field, Kind, rounded, with_unit},
    read,
};

/// The section of the panel with the sweep and the comparison.
pub const COMPARED: usize = 4;

const SWEEP_STEPS: usize = 24;
const THREADS: usize = 4;

/// Another design whose lines are drawn beside those of this one.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Compared<T> {
    pub name: String,
    pub design: Box<T>,
}

/// A value that goes from one limit to another, and what is plotted for it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sweep {
    pub section: usize,
    pub row: usize,
    pub from: f64,
    pub to: f64,
    pub outcome: usize,
}

impl Default for Sweep {
    fn default() -> Self {
        // The angle of a wing and the forward speed of a propeller.
        Self {
            section: 3,
            row: 1,
            from: 0.,
            to: 12.,
            outcome: 2,
        }
    }
}

/// How the flow and the surface are.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Conditions {
    /// How much the speed of the free flow varies, in percent of it.
    pub turbulence: f64,
    /// The height of grains on the surface, in µm.
    pub grains: Option<f64>,
}

impl Default for Conditions {
    fn default() -> Self {
        Self {
            turbulence: 0.07,
            grains: None,
        }
    }
}

impl Conditions {
    pub fn fields(&mut self, section: usize) -> [Field<'_>; 2] {
        [
            Field {
                section,
                row: 7,
                name: "Turbulence of the Flow",
                kind: Kind::Number {
                    value: &mut self.turbulence,
                    unit: "%",
                    allowed: [0.01, 20.],
                },
            },
            Field {
                section,
                row: 8,
                name: "Grains on the Surface",
                kind: Kind::Optional {
                    value: &mut self.grains,
                    unit: "µm",
                    allowed: [0.01, 1e5],
                    none: "Smooth",
                },
            },
        ]
    }

    /// For a chord in metres.
    pub fn stream(&self, reynolds: f64, chord: f64) -> Stream {
        Stream {
            reynolds: reynolds.max(1e4),
            turbulence: self.turbulence / 100.,
            grains: (self.grains.unwrap_or_default() * 1e-6 / chord).min(0.01),
        }
    }
}

/// A design with a few numbers that tell how good it is.
pub trait Measured: Subject + Send + Sync {
    /// The names and the units.
    const OUTCOMES: &'static [(&'static str, &'static str)];

    fn outcomes(&self) -> Vec<f64>;
    fn compared(&mut self) -> &mut Option<Compared<Self>>;
    fn sweep(&mut self) -> &mut Sweep;
    fn import(&mut self, name: &str, text: &str) -> Result<()>;
    /// What a person sees of the flow, and which value of it.
    fn look(&mut self) -> (&mut Look, &mut usize);

    /// This design without the ones that it is compared with.
    fn alone(&self) -> Self {
        let mut alone = self.clone();
        *alone.compared() = None;
        alone
    }
}

pub const ACTS: &[&str] = &[
    "compare",
    "stop_comparing",
    "import_aerofoil",
    "move_layer",
    "place_probe",
    "show_space",
];

/// The changes that every design knows.
pub fn act<T: Measured + DeserializeOwned>(
    design: &mut T,
    method: &str,
    params: Value,
) -> Result<()> {
    #[derive(Deserialize)]
    struct Named {
        name: String,
        /// The file of a design or an aerofoil. The design itself without it.
        text: Option<String>,
    }
    if method == "stop_comparing" {
        *design.compared() = None;
        return Ok(());
    }
    if matches!(method, "move_layer" | "place_probe" | "show_space") {
        let (look, view) = design.look();
        return look.act(view, method, params);
    }
    let Named { name, text } = read(params)?;
    if method == "import_aerofoil" {
        return design.import(&name, &text.unwrap_or_default());
    }
    let other = match text {
        Some(text) => {
            let read: T = serde_json::from_str(&text)
                .map_err(|error| format!("The file is not a design of this kind: {error}"))?;
            read.check()?;
            read.alone()
        }
        None => design.alone(),
    };
    *design.compared() = Some(Compared {
        name,
        design: Box::new(other),
    });
    Ok(())
}

/// A value of a design that can sweep.
struct Swept {
    place: (usize, usize),
    name: &'static str,
    unit: &'static str,
    allowed: [f64; 2],
    range: [f64; 2],
}

fn swept<T: Measured>(design: &mut T) -> Vec<Swept> {
    let fields = design.fields().into_iter();
    let fields = fields.filter(|field| field.section < COMPARED);
    fields
        .filter_map(|field| {
            let range = field.range()?;
            let Kind::Number { unit, allowed, .. } = &field.kind else {
                return None;
            };
            Some(Swept {
                place: (field.section, field.row),
                name: field.name,
                unit,
                allowed: *allowed,
                range,
            })
        })
        .collect()
}

/// The values of a sweep, for a design whose sweep is shown.
pub fn sweep_fields<'a, T: Measured>(design: &T, sweep: &'a mut Sweep) -> Vec<Field<'a>> {
    let values = swept(&mut without_sweep(design));
    let chosen = values
        .iter()
        .position(|value| value.place == (sweep.section, sweep.row));
    let (unit, allowed) = chosen.map_or(("", [-1e9, 1e9]), |index| {
        (values[index].unit, values[index].allowed)
    });
    let names = values.iter().map(|value| value.name).collect();
    let Sweep {
        section,
        row,
        from,
        to,
        outcome,
    } = sweep;
    let shown = *outcome;
    // The choice writes the limits, so they are typed as text beside it.
    let limits = [*from, *to];
    let cell = std::rc::Rc::new(std::cell::RefCell::new((section, row, from, to)));
    let typed = |index: usize| {
        let cell = cell.clone();
        Kind::Typed {
            text: with_unit(limits[index], unit),
            set: Box::new(move |text| {
                let value = crate::fields::parse(text)?;
                if !(allowed[0]..=allowed[1]).contains(&value) {
                    let [lowest, highest] = allowed.map(rounded);
                    return Err(format!("It has to be between {lowest} and {highest}."));
                }
                let mut cell = cell.borrow_mut();
                *(if index == 0 {
                    &mut *cell.2
                } else {
                    &mut *cell.3
                }) = value;
                Ok(())
            }),
        }
    };
    let (from, to) = (typed(0), typed(1));
    let field = |row, name, kind| Field {
        section: COMPARED,
        row,
        name,
        kind,
    };
    vec![
        field(
            0,
            "Sweep",
            Kind::Choice {
                names,
                chosen: chosen.unwrap_or(usize::MAX),
                choose: Box::new(move |index| {
                    let mut cell = cell.borrow_mut();
                    let value = &values[index];
                    (*cell.0, *cell.1) = value.place;
                    [*cell.2, *cell.3] = value.range;
                }),
            },
        ),
        field(1, "From", from),
        field(2, "To", to),
        field(
            3,
            "Show",
            Kind::Choice {
                names: T::OUTCOMES.iter().map(|(name, _)| *name).collect(),
                chosen: shown,
                choose: Box::new(|index| *outcome = index),
            },
        ),
    ]
}

/// Asking a design for its fields would ask for the fields of its sweep again.
fn without_sweep<T: Measured>(design: &T) -> T {
    let mut alone = design.alone();
    *alone.shown_plots() = None;
    alone
}

pub fn check_sweep<T: Measured>(sweep: &Sweep) -> Result<()> {
    if sweep.outcome < T::OUTCOMES.len() && sweep.from.is_finite() && sweep.to.is_finite() {
        Ok(())
    } else {
        Err("The sweep has no meaning.".into())
    }
}

/// The outcome for values between the limits of the sweep. Values that the
/// design cannot have are left out.
fn sweep_line<T: Measured>(design: &T, sweep: &Sweep) -> Vec<[f64; 2]> {
    let design = without_sweep(design);
    let measure = |index: usize| {
        let share = index as f64 / SWEEP_STEPS as f64;
        let value = sweep.from + (sweep.to - sweep.from) * share;
        let mut design = design.clone();
        let place = (sweep.section, sweep.row);
        let mut fields = design.fields().into_iter();
        fields
            .find(|field| (field.section, field.row) == place)?
            .set(&rounded(value))
            .ok()?;
        drop(fields);
        design.settle().and_then(|()| design.check()).ok()?;
        let outcome = *design.outcomes().get(sweep.outcome)?;
        outcome.is_finite().then_some([value, outcome])
    };
    let mut line: Vec<_> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS)
            .map(|first| {
                let steps = (first..=SWEEP_STEPS).step_by(THREADS);
                scope.spawn(move || steps.filter_map(measure).collect::<Vec<_>>())
            })
            .collect();
        let parts = threads.into_iter().filter_map(|part| part.join().ok());
        parts.flatten().collect()
    });
    line.sort_by(|one, other| one[0].total_cmp(&other[0]));
    line
}

pub fn sweep_chart<T: Measured>(design: &T, compared: Option<(&str, &T)>) -> Chart {
    let sweep = design.clone().sweep().clone();
    let values = swept(&mut without_sweep(design));
    let value = values
        .iter()
        .find(|value| value.place == (sweep.section, sweep.row));
    let across = value.map_or(("Nothing Chosen", ""), |value| (value.name, value.unit));
    let up = T::OUTCOMES[sweep.outcome];
    let mut lines = vec![Line::new(
        "This Design",
        Tone::Main,
        sweep_line(design, &sweep),
    )];
    lines.extend(
        compared.map(|(name, other)| Line::new(name, Tone::Fourth, sweep_line(other, &sweep))),
    );
    let title = format!("{} by {}", up.0, across.0);
    Chart::new("sweep", &title, across, up, lines)
}

/// The outcomes of a design next to those of another.
pub fn compared_readings<T: Measured>(own: &[f64], other: &[f64], name: &str) -> Vec<String> {
    let lines = T::OUTCOMES.iter().zip(own.iter().zip(other));
    let lines = lines
        .filter(|(_, (own, other))| own.is_finite() && other.is_finite())
        .map(|((outcome, unit), (own, other))| {
            let change = 100. * (own - other) / other.abs();
            let change = if change.is_finite() && change.abs() < 1e4 {
                format!(" ({change:+.1}%)")
            } else {
                String::new()
            };
            format!(
                "{outcome}: {}, was {}{change}",
                with_unit(*own, unit),
                with_unit(*other, unit)
            )
        });
    std::iter::once(format!("Compared with {name}"))
        .chain(lines)
        .collect()
}

/// Draws the lines of another design into the charts of this one.
pub fn compare_charts(charts: &mut [Chart], others: Vec<Chart>, name: &str) {
    for other in others {
        if let Some(chart) = charts.iter_mut().find(|chart| chart.id == other.id) {
            chart.add_compared(other, name);
        }
    }
}
