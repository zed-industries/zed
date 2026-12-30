//! Quick estimates of heat: a chip with or without a heat sink, a wall, a fin,
//! and a block that warms up or cools down.

mod cases;
#[cfg(test)]
mod tests;

use std::{path::PathBuf, sync::Mutex, time::SystemTime};

use engineering_heat::{Flow, Medium, Surroundings};
use engineering_materials::{Library, Material, Property};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Result,
    chart::{Chart, Line, Tone},
    document::{Plots, Subject},
    fields::{Field, Kind, Slider, rounded, with_unit},
    flow::{Solid, check_fields, command, tidy},
    read,
};
use cases::{BlockState, FinState, Place, SinkState};

const CASE: usize = 0;
const PART: usize = 1;
const SINK: usize = 2;
const AROUND: usize = 3;

struct Known {
    own: Option<PathBuf>,
    changed: Option<SystemTime>,
    library: Option<&'static Library>,
}

static MATERIALS: Mutex<Known> = Mutex::new(Known {
    own: None,
    changed: None,
    library: None,
});

/// Tells where the materials are that a person defined.
pub fn use_materials(own: Option<PathBuf>) {
    let mut known = MATERIALS.lock().unwrap_or_else(|error| error.into_inner());
    known.own = own;
    known.library = None;
}

/// The materials as they are now. A person can change them at any time.
fn library() -> Option<&'static Library> {
    let mut known = MATERIALS.lock().unwrap_or_else(|error| error.into_inner());
    let own = known.own.clone();
    let metadata = own.as_ref().and_then(|own| own.metadata().ok());
    let changed = metadata.and_then(|metadata| metadata.modified().ok());
    if known.library.is_none() || known.changed != changed {
        let read = own.map_or_else(Library::supplied_only, |own| {
            Library::read(&own).or_else(|error| {
                eprintln!("could not read your materials: {error:#}");
                Library::supplied_only()
            })
        });
        // A person changes materials so rarely that the old lists may stay,
        // and the names in them live as long as the values that show them.
        known.library = read.ok().map(|library| &*Box::leak(Box::new(library)));
        known.changed = changed;
    }
    known.library
}

/// What a design keeps of a material, so that it stays the same if the library
/// changes.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Substance {
    name: String,
    /// In W/(m·K).
    conductivity: f64,
    /// In kg/m³.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    density: Option<f64>,
    /// In J/(kg·K).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    heat_capacity: Option<f64>,
}

impl Substance {
    fn new(name: &str, conductivity: f64, density: f64, heat_capacity: f64) -> Self {
        Self {
            name: name.into(),
            conductivity,
            density: Some(density),
            heat_capacity: Some(heat_capacity),
        }
    }

    fn aluminum() -> Self {
        Self::new("Aluminum 6061-T6", 167., 2700., 896.)
    }

    fn of(material: &Material) -> Option<Self> {
        Some(Self {
            name: material.name.clone(),
            conductivity: material.value(Property::Conductivity)?,
            density: material.value(Property::Density),
            heat_capacity: material.value(Property::SpecificHeat),
        })
    }

    fn can_store_heat(&self) -> bool {
        self.density.is_some() && self.heat_capacity.is_some()
    }

    fn check(&self) -> Result<()> {
        let values = [Some(self.conductivity), self.density, self.heat_capacity];
        if values
            .into_iter()
            .flatten()
            .all(|value| value > 0. && value < 1e6)
        {
            return Ok(());
        }
        Err(format!("{} has a value that is not possible.", self.name))
    }

    /// A choice between all materials whose values are known.
    fn field(&mut self, section: usize, row: usize, name: &'static str, stores: bool) -> Field<'_> {
        let known = library().into_iter().flat_map(Library::all);
        let known = known.filter_map(|material| Some((&*material.name, Self::of(material)?)));
        let mut known: Vec<(&str, Self)> = known
            .filter(|(_, it)| !stores || it.can_store_heat())
            .collect();
        let chosen = known.iter().position(|(name, _)| *name == self.name);
        let chosen = chosen.unwrap_or_else(|| {
            known.push(("Only in This File", self.clone()));
            known.len() - 1
        });
        Field {
            section,
            row,
            name,
            kind: Kind::Choice {
                names: known.iter().map(|(name, _)| *name).collect(),
                chosen,
                choose: Box::new(move |index| *self = known.swap_remove(index).1),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Case {
    #[default]
    Chip,
    Wall,
    Fin,
    Block,
}

impl Case {
    const ALL: [(Self, &'static str); 4] = [
        (Self::Chip, "Chip and Heat Sink"),
        (Self::Wall, "Heat Through a Wall"),
        (Self::Fin, "One Fin or Rod"),
        (Self::Block, "Warming Up or Cooling Down"),
    ];
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Chip {
    /// In W.
    heat: f64,
    /// From the junction to the case, in K/W.
    inside: f64,
    /// From the junction to still air without a heat sink, in K/W.
    alone: f64,
    /// Of the junction, in °C.
    limit: f64,
    has_sink: bool,
    /// The face on the heat sink, in mm.
    contact_length: f64,
    contact_width: f64,
    pad_thickness: f64,
    pad_conductivity: f64,
}

impl Default for Chip {
    fn default() -> Self {
        Self {
            heat: 10.,
            inside: 1.5,
            alone: 62.,
            limit: 125.,
            has_sink: true,
            contact_length: 15.,
            contact_width: 10.,
            pad_thickness: 0.2,
            pad_conductivity: 1.5,
        }
    }
}

/// A plate with straight fins that stand upright. In mm.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Sink {
    material: Substance,
    /// Along the fins, and so along the air.
    length: f64,
    width: f64,
    base: f64,
    count: usize,
    height: f64,
    thickness: f64,
}

impl Default for Sink {
    fn default() -> Self {
        Self {
            material: Substance::aluminum(),
            length: 60.,
            width: 50.,
            base: 5.,
            count: 6,
            height: 25.,
            thickness: 1.5,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Layer {
    material: Substance,
    /// In mm.
    thickness: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Wall {
    /// In m².
    area: f64,
    inside: f64,
    outside: f64,
    /// In W/(m²·K), with radiation.
    inside_film: f64,
    outside_film: f64,
    /// How many layers there have to be.
    count: usize,
    layers: Vec<Layer>,
}

impl Default for Wall {
    fn default() -> Self {
        let layer = |material, thickness| Layer {
            material,
            thickness,
        };
        Self {
            area: 1.,
            inside: 60.,
            outside: 20.,
            // ISO 6946: 0.13 and 0.04 m²·K/W.
            inside_film: 7.7,
            outside_film: 25.,
            count: 2,
            layers: vec![
                layer(Substance::new("ABS (typical)", 0.17, 1040., 1300.), 3.),
                layer(Substance::aluminum(), 2.),
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Shape {
    #[default]
    Flat,
    Round,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Fin {
    shape: Shape,
    material: Substance,
    /// In °C.
    root: f64,
    /// In mm.
    length: f64,
    width: f64,
    /// Or the diameter.
    thickness: f64,
}

impl Default for Fin {
    fn default() -> Self {
        Self {
            shape: Shape::Flat,
            material: Substance::aluminum(),
            root: 80.,
            length: 50.,
            width: 40.,
            thickness: 2.,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Block {
    material: Substance,
    /// In mm.
    length: f64,
    width: f64,
    height: f64,
    /// In °C.
    start: f64,
    /// In W.
    heat: f64,
    target: Option<f64>,
    /// In minutes.
    duration: Option<f64>,
}

impl Default for Block {
    fn default() -> Self {
        Self {
            material: Substance::aluminum(),
            length: 100.,
            width: 60.,
            height: 20.,
            start: 25.,
            heat: 15.,
            target: Some(60.),
            duration: None,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Design {
    version: u32,
    #[serde(default)]
    case: Case,
    #[serde(default)]
    chip: Chip,
    #[serde(default)]
    sink: Sink,
    #[serde(default)]
    wall: Wall,
    #[serde(default)]
    fin: Fin,
    #[serde(default)]
    block: Block,
    #[serde(default)]
    around: Surroundings,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sliders: Vec<Slider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plots: Option<Vec<String>>,
}

pub struct Results {
    design: Design,
    found: Found,
    charts: Vec<Chart>,
}

/// For the cooling of the formulas first, and then for the least and the most
/// cooling that is likely.
enum Found {
    Chip {
        paths: [Vec<Place>; 3],
        sink: Option<SinkState>,
        /// Of the junction without a heat sink.
        alone: f64,
        most_heat: Option<f64>,
    },
    Wall,
    Fin([FinState; 3]),
    Block([BlockState; 3]),
}

const PLOTS: &[(&str, &str)] = &[
    ("path", "Temperature Along the Way"),
    ("power", "Heat of the Chip"),
    ("size", "Height of the Fins"),
    ("speed", "Speed of the Air"),
    ("time", "Temperature Over Time"),
];
const LAYOUTS: &[(&str, &[&str])] = &[
    ("All Plots", &["path", "power", "size", "speed", "time"]),
    ("Temperatures Only", &["path", "time"]),
];

/// How far a value can be from the first one.
fn likely([value, worst, best]: [f64; 3], unit: &str) -> String {
    let (low, high) = (worst.min(best), worst.max(best));
    if high - low < 0.005 * value.abs().max(1.) {
        return with_unit(value, unit);
    }
    let [value, low, high] = [value, low, high].map(whole);
    format!("{value} {unit} (likely {low} to {high})")
}

/// No estimate is better than three digits.
fn whole(value: f64) -> String {
    let size = value.abs().max(1e-9).log10().floor() as i32;
    let digits = (2 - size).clamp(0, 6) as usize;
    let text = format!("{value:.digits$}");
    if text.contains('.') {
        return text.trim_end_matches('0').trim_end_matches('.').into();
    }
    text
}

fn with_time(seconds: f64) -> String {
    match seconds {
        ..120. => with_unit(seconds, "s"),
        120. ..7200. => format!("{} min", whole(seconds / 60.)),
        _ => format!("{} h", whole(seconds / 3600.)),
    }
}

impl Design {
    fn has_sink(&self) -> bool {
        self.case == Case::Chip && self.chip.has_sink
    }

    fn coolings(&self) -> [f64; 3] {
        let doubt = self.around.flow.doubt();
        [1., 1. - doubt, 1. + doubt]
    }

    fn find(&self) -> Found {
        let around = &self.around;
        let coolings = self.coolings();
        match self.case {
            Case::Chip => {
                let Self { chip, sink, .. } = self;
                let first = |path: Vec<Place>| path.first().map_or(f64::NAN, |it| it.temperature);
                Found::Chip {
                    paths: coolings.map(|cooling| chip.path(sink, around, chip.heat, cooling)),
                    sink: chip.has_sink.then(|| sink.state(around, chip.heat, 1.)),
                    alone: first(chip.path_alone(around, chip.heat, 1.)),
                    most_heat: chip.most_heat(sink, around, coolings[1]),
                }
            }
            Case::Wall => Found::Wall,
            Case::Fin => Found::Fin(coolings.map(|cooling| self.fin.state(around, cooling))),
            Case::Block => Found::Block(coolings.map(|cooling| self.block.state(around, cooling))),
        }
    }

    /// The junction for each of some designs that differ in one value.
    fn against(
        &self,
        id: &'static str,
        title: &str,
        across: (&str, &str),
        now: f64,
        values: impl Iterator<Item = f64> + Clone,
        change: impl Fn(&mut Self, f64),
    ) -> Chart {
        let names = ["Expected", "Less Cooling", "More Cooling"];
        let tones = [Tone::Main, Tone::Muted, Tone::Muted];
        let junction = |value: f64, cooling: f64| {
            let mut design = self.clone();
            change(&mut design, value);
            let Self {
                chip, sink, around, ..
            } = &design;
            chip.junction(sink, around, chip.heat, cooling)
        };
        let is_certain = self.around.flow.doubt() == 0.;
        let lines = self.coolings().into_iter().zip(names).zip(tones);
        let mut lines: Vec<_> = lines
            .take(if is_certain { 1 } else { 3 })
            .map(|((cooling, name), tone)| {
                let points = values
                    .clone()
                    .map(|value| [value, junction(value, cooling)]);
                Line::new(name, tone, points.collect())
            })
            .collect();
        let ends = [values.clone().next(), values.clone().last()];
        let limit = ends
            .into_iter()
            .flatten()
            .map(|value| [value, self.chip.limit]);
        lines.push(Line::new("Limit", Tone::Limit, limit.collect()));
        Chart::new(id, title, across, ("Junction", "°C"), lines)
            .mark("Now", [now, junction(now, 1.)])
    }

    fn charts(&self, found: &Found) -> Vec<Chart> {
        let temperature = ("Temperature", "°C");
        match found {
            Found::Chip { paths, .. } => {
                let mut total = 0.;
                let mut places: Vec<_> = paths[0]
                    .iter()
                    .rev()
                    .map(|place| {
                        total += place.resistance;
                        (place.name, [total, place.temperature])
                    })
                    .collect();
                places.dedup_by(|next, last| (next.1[0] - last.1[0]).abs() < total * 0.01);
                let points = places.iter().map(|(_, at)| *at).collect();
                let mut path = Chart::new(
                    "path",
                    "From the Air to the Junction",
                    ("Thermal Resistance", "K/W"),
                    temperature,
                    vec![Line::new("", Tone::Main, points)],
                );
                for (name, at) in places {
                    path = path.mark(name, at);
                }
                let steps = |lowest: f64, highest: f64| {
                    (0..=40).map(move |step| {
                        let share = f64::from(step) / 40.;
                        lowest + (highest - lowest) * share
                    })
                };
                let heat = self.chip.heat;
                let mut charts = vec![
                    path,
                    self.against(
                        "power",
                        "Junction for Other Amounts of Heat",
                        ("Heat", "W"),
                        heat,
                        steps(heat * 0.05, heat * 2.),
                        |design, heat| design.chip.heat = heat,
                    ),
                ];
                if self.chip.has_sink {
                    let height = self.sink.height;
                    charts.push(self.against(
                        "size",
                        "Junction for Other Heights of the Fins",
                        ("Fin Height", "mm"),
                        height,
                        steps((height * 0.2).max(1.), height * 2.5),
                        |design, height| design.sink.height = height,
                    ));
                }
                if self.around.flow == Flow::Moving && self.chip.has_sink {
                    let speed = self.around.speed;
                    charts.push(self.against(
                        "speed",
                        "Junction for Other Speeds of the Air",
                        ("Speed", "m/s"),
                        speed,
                        steps((speed * 0.1).max(0.05), speed * 3.),
                        |design, speed| design.around.speed = speed,
                    ));
                }
                charts
            }
            Found::Wall => {
                let points = self.wall.profile();
                let points = points.into_iter().map(|[place, warm]| [place * 1e3, warm]);
                let points: Vec<_> = points.collect();
                let mut chart = Chart::new(
                    "path",
                    "Temperature Through the Wall",
                    ("From the Inside", "mm"),
                    temperature,
                    vec![Line::new("", Tone::Main, points.clone())],
                );
                let count = points.len();
                for (index, point) in points.into_iter().enumerate() {
                    let name = match index {
                        0 => "Inside".into(),
                        _ if index + 1 == count => "Outside".into(),
                        _ => format!("Layer {} to {}", index, index + 1),
                    };
                    chart = chart.mark(name, point);
                }
                vec![chart]
            }
            Found::Fin(states) => {
                let lines = states.iter().zip([
                    ("Expected", Tone::Main),
                    ("Less Cooling", Tone::Muted),
                    ("More Cooling", Tone::Muted),
                ]);
                let is_certain = self.around.flow.doubt() == 0.;
                let lines = lines.take(if is_certain { 1 } else { 3 });
                let lines = lines.map(|(state, (name, tone))| {
                    let points = state
                        .profile
                        .iter()
                        .map(|[place, warm]| [place * 1e3, *warm]);
                    Line::new(name, tone, points.collect())
                });
                vec![Chart::new(
                    "path",
                    "Temperature Along the Fin",
                    ("From the Root", "mm"),
                    temperature,
                    lines.collect(),
                )]
            }
            Found::Block(states) => {
                let longest = states[0].course.last().map_or(0., |[time, _]| *time);
                let (size, unit) = match longest {
                    ..120. => (1., "s"),
                    120. ..7200. => (60., "min"),
                    _ => (3600., "h"),
                };
                let is_certain = self.around.flow.doubt() == 0.;
                let names = [
                    ("Expected", Tone::Main),
                    ("Less Cooling", Tone::Muted),
                    ("More Cooling", Tone::Muted),
                ];
                let lines = states.iter().zip(names);
                let lines = lines.take(if is_certain { 1 } else { 3 });
                let mut lines: Vec<_> = lines
                    .map(|(state, (name, tone))| {
                        let points = state.course.iter().filter(|[time, _]| *time <= longest);
                        let points = points.map(|[time, warm]| [time / size, *warm]);
                        Line::new(name, tone, points.collect())
                    })
                    .collect();
                if let Some(target) = self.block.target {
                    let points = vec![[0., target], [longest / size, target]];
                    lines.push(Line::new("Wanted", Tone::Limit, points));
                }
                vec![Chart::new(
                    "time",
                    "Temperature Over Time",
                    ("Time", unit),
                    temperature,
                    lines,
                )]
            }
        }
    }

    /// The smallest heat sink on the same base that is cool enough even with
    /// the least cooling that is likely.
    fn fit_sink(&mut self) -> Result<()> {
        if self.case != Case::Chip {
            return Err("Only a chip has a heat sink.".into());
        }
        self.chip.has_sink = true;
        let worst = self.coolings()[1];
        let mut sink = self.sink.clone();
        let mut coolest = f64::INFINITY;
        for height in 3..=150 {
            sink.height = f64::from(height);
            let mut best: Option<(f64, usize)> = None;
            for count in 2..=80 {
                sink.count = count;
                if sink.gap() < 1. {
                    break;
                }
                let chip = &self.chip;
                let junction = chip.junction(&sink, &self.around, chip.heat, worst);
                if best.is_none_or(|(best, _)| junction < best) {
                    best = Some((junction, count));
                }
            }
            let Some((junction, count)) = best else {
                return Err("The fins are too thick for this width.".into());
            };
            coolest = coolest.min(junction);
            if junction <= self.chip.limit {
                (self.sink.height, self.sink.count) = (sink.height, count);
                return Ok(());
            }
        }
        Err(format!(
            "No heat sink with this base is enough: the junction could still reach {} °C. \
             Try a larger base, a fan, or a thinner thermal pad.",
            whole(coolest)
        ))
    }

    fn fit_fan(&mut self) -> Result<()> {
        if !self.has_sink() {
            return Err("Add a heat sink first.".into());
        }
        let mut around = self.around.clone();
        around.flow = Flow::Moving;
        let worst = 1. - Flow::Moving.doubt();
        let chip = &self.chip;
        let found = (1..=200).map(|step| f64::from(step) / 10.).find(|speed| {
            around.speed = *speed;
            chip.junction(&self.sink, &around, chip.heat, worst) <= chip.limit
        });
        around.speed = found.ok_or("Not even air at 20 m/s is enough for this heat sink.")?;
        self.around = around;
        Ok(())
    }

    fn solid(&self) -> Result<Solid> {
        if !self.has_sink() {
            return Err("Only a heat sink can become a part. Choose Chip and Heat Sink.".into());
        }
        let Sink {
            length,
            width,
            base,
            count,
            height,
            thickness,
            ..
        } = self.sink;
        let block = |width: f64, height: f64, corner: [f64; 3]| {
            command(
                "solid.box",
                json!({ "length": length, "width": width, "height": height, "corner": corner }),
            )
        };
        let mut commands = vec![block(width, base, [0.; 3])];
        let step = thickness + self.sink.gap();
        let fins = (0..count).map(|fin| {
            // The last fin has to end exactly where the base does.
            let place = if fin + 1 == count {
                width - thickness
            } else {
                tidy(fin as f64 * step)
            };
            block(thickness, height, [0., place, base])
        });
        commands.extend(fins);
        let fins: Vec<_> = (2..=count + 1).map(|body| format!("Body{body}")).collect();
        commands.push(command(
            "solid.combine",
            json!({ "target": "Body1", "tools": fins, "operation": "join" }),
        ));
        Ok(Solid {
            commands,
            body: "Body1",
            notes: vec![
                "The heat sink has sharp edges and no holes for screws.".into(),
                format!(
                    "Choose {} as its material in Mechanical CAD.",
                    self.sink.material.name
                ),
                "It is a new part: later changes here do not reach it.".into(),
            ],
            options: Vec::new(),
        })
    }
}

/// In °C.
const TEMPERATURES: [f64; 2] = [-150., 1500.];

fn number<'a>(
    row: usize,
    name: &'static str,
    value: &'a mut f64,
    unit: &'static str,
    allowed: [f64; 2],
) -> Field<'a> {
    Field {
        section: PART,
        row,
        name,
        kind: Kind::Number {
            value,
            unit,
            allowed,
        },
    }
}

impl Chip {
    fn fields(&mut self) -> Vec<Field<'_>> {
        let mut fields = Vec::new();
        let has_sink = self.has_sink;
        fields.push(number(0, "Heat", &mut self.heat, "W", [1e-3, 5000.]));
        fields.push(number(
            1,
            "Highest Junction",
            &mut self.limit,
            "°C",
            [0., 400.],
        ));
        fields.push(number(
            2,
            "Junction to Case",
            &mut self.inside,
            "K/W",
            [0., 1000.],
        ));
        fields.push(number(
            3,
            "Alone in Still Air",
            &mut self.alone,
            "K/W",
            [0.1, 5000.],
        ));
        fields.push(Field {
            section: PART,
            row: 4,
            name: "Heat Sink",
            kind: Kind::Switch(&mut self.has_sink),
        });
        if has_sink {
            let sizes = [0.5, 1000.];
            let (length, width) = (&mut self.contact_length, &mut self.contact_width);
            let (thick, conducts) = (&mut self.pad_thickness, &mut self.pad_conductivity);
            fields.push(number(5, "Contact Length", length, "mm", sizes));
            fields.push(number(6, "Contact Width", width, "mm", sizes));
            fields.push(number(7, "Thermal Pad Thickness", thick, "mm", [0., 20.]));
            fields.push(number(
                8,
                "Thermal Pad Conductivity",
                conducts,
                "W/(m·K)",
                [0.05, 2000.],
            ));
        }
        fields
    }
}

impl Wall {
    fn fields(&mut self) -> Vec<Field<'_>> {
        let mut fields = Vec::new();
        const NAMES: [[&str; 2]; 4] = [
            ["Layer 1", "Layer 1 Thickness"],
            ["Layer 2", "Layer 2 Thickness"],
            ["Layer 3", "Layer 3 Thickness"],
            ["Layer 4", "Layer 4 Thickness"],
        ];
        let films = [0.1, 1e5];
        fields.push(number(20, "Area", &mut self.area, "m²", [1e-6, 1e6]));
        fields.push(number(
            21,
            "Air Inside",
            &mut self.inside,
            "°C",
            TEMPERATURES,
        ));
        fields.push(number(
            22,
            "Air Outside",
            &mut self.outside,
            "°C",
            TEMPERATURES,
        ));
        fields.push(number(
            23,
            "Cooling Inside",
            &mut self.inside_film,
            "W/(m²·K)",
            films,
        ));
        fields.push(number(
            24,
            "Cooling Outside",
            &mut self.outside_film,
            "W/(m²·K)",
            films,
        ));
        fields.push(Field {
            section: PART,
            row: 25,
            name: "Layers",
            kind: Kind::Whole {
                value: &mut self.count,
                allowed: [1, NAMES.len()],
            },
        });
        for (index, layer) in self.layers.iter_mut().enumerate().take(NAMES.len()) {
            let [material, thickness] = NAMES[index];
            let row = 30 + index * 2;
            fields.push(layer.material.field(PART, row, material, false));
            fields.push(number(
                row + 1,
                thickness,
                &mut layer.thickness,
                "mm",
                [1e-3, 1e4],
            ));
        }

        fields
    }
}

impl Fin {
    fn fields(&mut self) -> Vec<Field<'_>> {
        let mut fields = Vec::new();
        let is_flat = self.shape == Shape::Flat;
        let shape = &mut self.shape;
        fields.push(Field {
            section: PART,
            row: 40,
            name: "Shape",
            kind: Kind::Choice {
                names: vec!["Flat Fin", "Round Rod"],
                chosen: usize::from(!is_flat),
                choose: Box::new(move |index| {
                    *shape = if index == 0 {
                        Shape::Flat
                    } else {
                        Shape::Round
                    };
                }),
            },
        });
        fields.push(self.material.field(PART, 41, "Material", false));
        let sizes = [0.01, 1e4];
        fields.push(number(
            42,
            "Temperature at Root",
            &mut self.root,
            "°C",
            TEMPERATURES,
        ));
        fields.push(number(43, "Length", &mut self.length, "mm", sizes));
        if is_flat {
            fields.push(number(44, "Width", &mut self.width, "mm", sizes));
        }
        let name = if is_flat { "Thickness" } else { "Diameter" };
        fields.push(number(45, name, &mut self.thickness, "mm", sizes));
        fields
    }
}

impl Block {
    fn fields(&mut self) -> Vec<Field<'_>> {
        let mut fields = Vec::new();
        let sizes = [0.1, 1e4];
        fields.push(self.material.field(PART, 60, "Material", true));
        fields.push(number(61, "Length", &mut self.length, "mm", sizes));
        fields.push(number(62, "Width", &mut self.width, "mm", sizes));
        fields.push(number(63, "Height", &mut self.height, "mm", sizes));
        fields.push(number(
            64,
            "Temperature at Start",
            &mut self.start,
            "°C",
            TEMPERATURES,
        ));
        fields.push(number(65, "Heat", &mut self.heat, "W", [0., 1e6]));
        fields.push(Field {
            section: PART,
            row: 66,
            name: "Wanted Temperature",
            kind: Kind::Optional {
                value: &mut self.target,
                unit: "°C",
                allowed: TEMPERATURES,
                none: "None",
            },
        });
        fields.push(Field {
            section: PART,
            row: 67,
            name: "Time Shown",
            kind: Kind::Optional {
                value: &mut self.duration,
                unit: "min",
                allowed: [1e-3, 1e6],
                none: "Automatic",
            },
        });
        fields
    }
}

impl Sink {
    fn fields(&mut self) -> Vec<Field<'_>> {
        let number = |row, name, value, allowed| Field {
            section: SINK,
            row,
            name,
            kind: Kind::Number {
                value,
                unit: "mm",
                allowed,
            },
        };
        vec![
            self.material.field(SINK, 0, "Material", false),
            number(1, "Length Along the Fins", &mut self.length, [2., 2000.]),
            number(2, "Width", &mut self.width, [2., 2000.]),
            number(3, "Base Thickness", &mut self.base, [0.2, 200.]),
            Field {
                section: SINK,
                row: 4,
                name: "Fins",
                kind: Kind::Whole {
                    value: &mut self.count,
                    allowed: [2, 200],
                },
            },
            number(5, "Fin Height", &mut self.height, [0.5, 1000.]),
            number(6, "Fin Thickness", &mut self.thickness, [0.1, 100.]),
        ]
    }
}

fn around_fields(around: &mut Surroundings) -> Vec<Field<'_>> {
    let Surroundings {
        flow,
        medium,
        temperature,
        speed,
        enclosure: [length, width, height],
        film,
        emissivity,
    } = around;
    let (now, is_water) = (*flow, *medium == Medium::Water);
    // Water in a closed box would need the outside of the box as well.
    let flows: Vec<_> = Flow::ALL
        .into_iter()
        .filter(|flow| !is_water || *flow != Flow::ClosedBox)
        .collect();
    let name = |flow: &Flow| match flow {
        Flow::Still if is_water => "Still Water",
        Flow::Moving if is_water => "Moving Water",
        _ => flow.name(),
    };
    let mut fields = vec![
        Field {
            section: AROUND,
            row: 0,
            name: "Cooled By",
            kind: Kind::Choice {
                names: flows.iter().map(name).collect(),
                chosen: flows.iter().position(|flow| *flow == now).unwrap_or(0),
                choose: Box::new(move |index| *flow = flows[index]),
            },
        },
        Field {
            section: AROUND,
            row: 1,
            name: "Medium",
            kind: Kind::Choice {
                names: vec!["Air", "Water"],
                chosen: usize::from(is_water),
                choose: Box::new(move |index| {
                    *medium = [Medium::Air, Medium::Water][index];
                }),
            },
        },
    ];
    let mut add = |row, name, value, unit, allowed| {
        fields.push(Field {
            section: AROUND,
            row,
            name,
            kind: Kind::Number {
                value,
                unit,
                allowed,
            },
        });
    };
    let (name, allowed) = match (now, is_water) {
        (Flow::ClosedBox, _) => ("Air Outside the Box", [-100., 500.]),
        (_, false) => ("Air Temperature", [-100., 500.]),
        (_, true) => ("Water Temperature", [1., 99.]),
    };
    add(2, name, temperature, "°C", allowed);
    match now {
        Flow::Still => {}
        Flow::Moving => add(3, "Speed", speed, "m/s", [0.01, 100.]),
        Flow::ClosedBox => {
            add(4, "Box Length", length, "mm", [5., 1e5]);
            add(5, "Box Width", width, "mm", [5., 1e5]);
            add(6, "Box Height", height, "mm", [5., 1e5]);
        }
        Flow::Typed => add(7, "Cooling Rate", film, "W/(m²·K)", [0.1, 1e5]),
    }
    if now != Flow::Typed && !is_water {
        add(8, "Emissivity", emissivity, "", [0., 1.]);
    }
    fields
}

impl Subject for Design {
    const EXTENSION: &'static str = "heat";

    type Results = Results;

    fn check(&self) -> Result<()> {
        if self.version != 1 {
            return Err("The estimate was saved by a newer version of Zee.".into());
        }
        if self.wall.layers.is_empty() || self.wall.layers.len() != self.wall.count {
            return Err("The number of layers of the wall is wrong.".into());
        }
        let layers = self.wall.layers.iter().map(|layer| &layer.material);
        let own = [
            &self.sink.material,
            &self.fin.material,
            &self.block.material,
        ];
        layers.chain(own).try_for_each(Substance::check)?;
        check_fields(self.clone().fields())?;
        if self.has_sink() {
            let Self { chip, sink, .. } = self;
            if sink.gap() < 0.2 {
                return Err("The fins would touch. Use fewer or thinner fins.".into());
            }
            let [long, short] = [
                chip.contact_length.max(chip.contact_width),
                chip.contact_length.min(chip.contact_width),
            ];
            if long > sink.length.max(sink.width) || short > sink.length.min(sink.width) {
                return Err("The chip is larger than the heat sink.".into());
            }
        }
        if self.case == Case::Block && !self.block.material.can_store_heat() {
            return Err("The density and heat capacity of this material are not known.".into());
        }
        if self.case == Case::Fin && (self.fin.root - self.around.temperature).abs() < 0.1 {
            return Err("The root has to be warmer or colder than what is around it.".into());
        }
        if self.case == Case::Fin
            && self.around.flow == Flow::ClosedBox
            && self.fin.root < self.around.temperature
        {
            return Err("In a closed box, the root has to be warmer than the air outside.".into());
        }
        Ok(())
    }

    fn settle(&mut self) -> Result<()> {
        let layer = self.wall.layers.last().cloned();
        let layer = layer.ok_or("A wall needs a layer.")?;
        self.wall.layers.resize(self.wall.count.clamp(1, 4), layer);
        if self.around.medium == Medium::Water {
            if self.around.flow == Flow::ClosedBox {
                self.around.flow = Flow::Still;
            }
            self.around.temperature = self.around.temperature.clamp(1., 99.);
        }
        Ok(())
    }

    fn section_names(&self) -> Vec<&'static str> {
        let part = match self.case {
            Case::Chip => "Chip",
            Case::Wall => "Wall",
            Case::Fin => "Fin",
            Case::Block => "Block",
        };
        vec!["Estimate", part, "Heat Sink", "Cooling"]
    }

    fn fields(&mut self) -> Vec<Field<'_>> {
        let (chosen, has_sink) = (self.case, self.has_sink());
        let names = Case::ALL.iter().map(|(_, name)| *name).collect();
        let Self {
            case,
            chip,
            sink,
            wall,
            fin,
            block,
            around,
            ..
        } = self;
        let mut fields = vec![Field {
            section: CASE,
            row: 0,
            name: "What",
            kind: Kind::Choice {
                names,
                chosen: chosen as usize,
                choose: Box::new(|index| *case = Case::ALL[index].0),
            },
        }];
        fields.extend(match chosen {
            Case::Chip => chip.fields(),
            Case::Wall => wall.fields(),
            Case::Fin => fin.fields(),
            Case::Block => block.fields(),
        });
        if has_sink {
            fields.extend(sink.fields());
        }
        // The air on both sides of a wall belongs to the wall.
        if chosen != Case::Wall {
            fields.extend(around_fields(around));
        }
        fields
    }

    fn sliders(&mut self) -> &mut Vec<Slider> {
        &mut self.sliders
    }

    fn solve(&self, _: Option<Results>) -> Results {
        let found = self.find();
        Results {
            charts: self.charts(&found),
            found,
            design: self.clone(),
        }
    }

    fn charts(results: &Results) -> Vec<Chart> {
        results.charts.clone()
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

    fn readings(results: &Results, section: usize) -> Vec<String> {
        results.readings(section)
    }

    fn warnings(results: &Results) -> Vec<String> {
        results.warnings()
    }

    fn acts() -> &'static [&'static str] {
        &["tune"]
    }

    fn act(&mut self, _: &Results, _: &str, params: Value) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Style {
            Sink,
            Fan,
        }
        #[derive(Deserialize)]
        struct Tune {
            style: Style,
        }
        match read::<Tune>(params)?.style {
            Style::Sink => self.fit_sink(),
            Style::Fan => self.fit_fan(),
        }
    }

    fn ask(&self, _: &Results, method: &str, _: Value) -> Result<Value> {
        match method {
            "solid" => crate::write(self.solid()?),
            _ => Err(format!("There is no command named {method}.")),
        }
    }
}

impl Results {
    fn readings(&self, section: usize) -> Vec<String> {
        let design = &self.design;
        match (&self.found, section) {
            (
                Found::Chip {
                    paths,
                    alone,
                    most_heat,
                    ..
                },
                PART,
            ) => {
                let chip = &design.chip;
                let junctions = [0, 1, 2].map(|index| {
                    let first = paths[index].first();
                    first.map_or(f64::NAN, |place| place.temperature)
                });
                let mut readings = vec![format!("Junction = {}", likely(junctions, "°C"))];
                readings.push(match most_heat {
                    Some(most) => format!("Safe up to about {} W", whole(*most)),
                    None => "Too warm at any amount of heat".into(),
                });
                let need = if *alone > chip.limit {
                    "it needs one"
                } else {
                    "it does not need one"
                };
                readings.push(format!(
                    "Without a heat sink ≈ {} °C, so {need}",
                    whole(*alone)
                ));
                let resistances = paths[0].windows(2).map(|pair| {
                    format!(
                        "{} to {} = {}",
                        pair[0].name,
                        pair[1].name,
                        with_unit(pair[0].resistance, "K/W")
                    )
                });
                readings.extend(resistances);
                readings
            }
            (
                Found::Chip {
                    sink: Some(state), ..
                },
                SINK,
            ) => {
                let sink = &design.sink;
                let mut readings = vec![
                    format!("Gap between fins = {}", with_unit(sink.gap(), "mm")),
                    format!("Fin efficiency = {:.0}%", state.efficiency * 100.),
                ];
                if let Some(density) = sink.material.density {
                    let fins = sink.count as f64 * sink.height * sink.thickness;
                    let volume = sink.length * (sink.width * sink.base + fins) / 1e9;
                    readings.push(format!("Mass = {}", with_unit(volume * density * 1e3, "g")));
                }
                readings
            }
            (
                Found::Chip {
                    sink: Some(state), ..
                },
                AROUND,
            ) => design.air_readings(state.air.temperature, state.film),
            (Found::Wall, PART) => {
                let wall = &design.wall;
                let flux = wall.flux();
                vec![
                    format!("Heat = {}", with_unit(flux * wall.area, "W")),
                    format!("Heat for each area = {}", with_unit(flux, "W/m²")),
                    format!(
                        "Transmittance (U) = {}",
                        with_unit(wall.transmittance(), "W/(m²·K)")
                    ),
                ]
            }
            (Found::Fin(states), PART) => {
                let tip = |state: &FinState| state.profile.last().map_or(f64::NAN, |it| it[1]);
                let [state, worst, best] = states;
                vec![
                    format!(
                        "Heat = {}",
                        likely([state.heat, worst.heat, best.heat], "W")
                    ),
                    format!("Tip = {}", likely([state, worst, best].map(tip), "°C")),
                    format!("Efficiency = {:.0}%", state.efficiency * 100.),
                    format!("{} times the heat of the bare root", whole(state.gain)),
                ]
            }
            (Found::Fin([state, ..]), AROUND) => {
                design.air_readings(state.air.temperature, state.film)
            }
            (Found::Block(states), PART) => {
                let [state, worst, best] = states;
                let mut readings = vec![
                    format!(
                        "Settles at {}",
                        likely([state.settled, worst.settled, best.settled], "°C")
                    ),
                    format!("63% of the change after {}", with_time(state.time_constant)),
                    format!("Mass = {}", with_unit(state.mass, "kg")),
                ];
                if let Some(target) = design.block.target {
                    let reached = cases::reaches(&state.course, target);
                    readings.push(match reached {
                        Some(time) => {
                            format!("Reaches {} °C after {}", rounded(target), with_time(time))
                        }
                        None => format!("Does not reach {} °C in this time", rounded(target)),
                    });
                }
                readings
            }
            (Found::Block([state, ..]), AROUND) if design.around.flow == Flow::ClosedBox => {
                vec![format!(
                    "Air in the box ≈ {} °C",
                    whole(state.air.temperature)
                )]
            }
            _ => Vec::new(),
        }
    }

    fn warnings(&self) -> Vec<String> {
        let design = &self.design;
        let around = &design.around;
        let mut warnings = Vec::new();
        let mut warmest = f64::NAN;
        match &self.found {
            Found::Chip { paths, sink, .. } => {
                let limit = design.chip.limit;
                let junction = |index: usize| paths[index].first().map(|it| it.temperature);
                if junction(0).is_some_and(|warm| warm > limit) {
                    warnings.push(format!(
                        "The junction gets warmer than its limit of {} °C.",
                        rounded(limit)
                    ));
                } else if junction(1).is_some_and(|warm| warm > limit) {
                    warnings.push(
                        "The junction can pass its limit if the air cools less than expected."
                            .into(),
                    );
                }
                if let Some(state) = sink {
                    warmest = state.base;
                    if around.flow != Flow::Typed && around.flow != Flow::Moving {
                        warnings.push(
                            "The fins have to stand upright, so that air can rise between them."
                                .into(),
                        );
                    }
                    if design.sink.gap() < 4. && around.flow == Flow::Still {
                        warnings.push(
                            "The fins are so close that little air rises between them.".into(),
                        );
                    }
                } else if around.flow == Flow::Moving || around.medium == Medium::Water {
                    warnings.push(
                        "Without a heat sink, only the value for still air is known. The real chip stays cooler."
                            .into(),
                    );
                }
            }
            Found::Wall => {}
            Found::Fin([state, ..]) => {
                warmest = design.fin.root;
                if state.gain < 2. {
                    warnings.push("The fin hardly helps, because it conducts too little.".into());
                }
            }
            Found::Block([state, ..]) => {
                warmest = state.settled.max(design.block.start);
                if state.biot > 0.1 {
                    warnings.push(
                        "The inside follows the surface slowly, so the block has no single temperature. The time is rough."
                            .into(),
                    );
                }
            }
        }
        let is_wet = design.case != Case::Wall && around.medium == Medium::Water;
        if is_wet && warmest > 100. {
            warnings.push("Water would boil on this surface, which is not included.".into());
        }
        warnings
    }
}

impl Design {
    fn air_readings(&self, air: f64, film: f64) -> Vec<String> {
        let mut readings = Vec::new();
        if self.around.flow == Flow::ClosedBox {
            readings.push(format!("Air in the box ≈ {} °C", whole(air)));
        }
        if self.around.flow != Flow::Typed {
            readings.push(format!("Cooling rate ≈ {} W/(m²·K)", whole(film)));
        }
        readings
    }
}
