//! The temperatures of a board: how its drawing becomes a model of its copper,
//! what a person says about the heat of its parts, and the map of the result.

use std::{
    collections::{BTreeMap, HashMap},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, ensure};
use engineering_heat::{Board, BoardLayer, FINE, Heated, Solution, Surroundings};
use gpui::SharedString;
use serde::{Deserialize, Serialize};

use crate::drawing::{BOARD_AREA, Geometry, Scene, Shape, points_of};

/// More cells than this in one layer take too long to solve.
const MOST_CELLS: f64 = 40_000.;
/// In millimetres. Smaller cells show nothing more of a usual board.
const SMALLEST_CELL: f64 = 0.4;
/// The copper on the wall of a hole, in metres.
const PLATING: f64 = 25e-6;
const COPPER: f64 = 390.;
/// A hole of a part holds a pin and solder.
const FILLED_HOLE: f64 = 60.;
/// In metres, where the board does not say.
const USUAL_COPPER: f64 = 35e-6;
const USUAL_BOARD: f64 = 1.51e-3;
const EXTENSION: &str = "board-heat";

/// What a person says about a board, in a file beside it. The files of KiCad
/// have no place for it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HeatSetup {
    version: u32,
    #[serde(default)]
    pub around: Surroundings,
    #[serde(default)]
    pub is_upright: bool,
    /// Above it, a part is too warm, in °C.
    #[serde(default = "usual_limit")]
    pub limit: f64,
    /// By their references.
    #[serde(default)]
    pub parts: BTreeMap<String, PartHeat>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PartHeat {
    /// In W.
    pub heat: f64,
    /// From the inside of the part to the board, in K/W.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub junction_to_board: Option<f64>,
}

fn usual_limit() -> f64 {
    85.
}

impl Default for HeatSetup {
    fn default() -> Self {
        Self {
            version: 1,
            around: Surroundings::default(),
            is_upright: false,
            limit: usual_limit(),
            parts: BTreeMap::new(),
        }
    }
}

impl HeatSetup {
    pub fn file(board: &Path) -> PathBuf {
        board.with_extension(EXTENSION)
    }

    /// The usual values if there is no file yet.
    pub fn read(board: &Path) -> Result<Self> {
        let file = Self::file(board);
        let text = match std::fs::read_to_string(&file) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            text => text.with_context(|| format!("could not read {}", file.display()))?,
        };
        let setup: Self = serde_json::from_str(&text)
            .with_context(|| format!("{} is not a file that Zee can read", file.display()))?;
        ensure!(
            setup.version == 1,
            "The heat of this board was saved by a newer version of Zee."
        );
        Ok(setup)
    }

    pub fn write(&self, board: &Path) -> Result<()> {
        let file = Self::file(board);
        let text = serde_json::to_string_pretty(self)? + "\n";
        let mut partial = file.clone().into_os_string();
        partial.push(".partial");
        std::fs::write(&partial, text)
            .and_then(|()| std::fs::rename(&partial, &file))
            .with_context(|| format!("could not write {}", file.display()))
    }
}

/// The reply to Kelvin's `components` command.
#[derive(Deserialize)]
pub struct Components {
    pub footprints: Vec<Component>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Component {
    pub id: SharedString,
    pub reference: String,
    #[serde(default)]
    pub value: String,
    /// In nanometres.
    x: f64,
    y: f64,
}

impl Component {
    pub fn place(&self) -> [f32; 2] {
        [self.x, self.y].map(|side| (side / 1e6) as f32)
    }
}

/// The reply to Kelvin's `board_stackup_report` command.
#[derive(Deserialize)]
pub struct Stackup {
    report: String,
}

impl Stackup {
    /// The thicknesses of the copper, and of what is between, in metres.
    fn thicknesses(&self, count: usize) -> (Vec<f64>, Vec<f64>) {
        let thickness = |line: &str| -> Option<f64> {
            let (_, text) = line.split_once("Thickness ")?;
            let number: f64 = text.split_whitespace().next()?.parse().ok()?;
            Some(number / 1e3)
        };
        let (mut copper, mut gaps) = (Vec::new(), vec![0.]);
        for line in self.report.lines() {
            let is_copper = line.contains("type \"copper\"");
            if is_copper {
                copper.push(thickness(line).unwrap_or(USUAL_COPPER));
                gaps.push(0.);
            } else if !line.contains("Solder Mask\"")
                && let (Some(gap), Some(thickness)) = (gaps.last_mut(), thickness(line))
            {
                *gap += thickness;
            }
        }
        let inner = gaps
            .get(1..gaps.len().saturating_sub(1))
            .unwrap_or_default();
        let is_known = copper.len() == count
            && copper.iter().all(|copper| *copper > 0.)
            && inner.iter().all(|gap| *gap > 0.);
        if is_known {
            return (copper.clone(), inner.to_vec());
        }
        let between = count.saturating_sub(1);
        let gap = USUAL_BOARD / between.max(1) as f64;
        (vec![USUAL_COPPER; count], vec![gap; between])
    }
}

/// A place of a layer of the board, and its share of the heat of a part.
#[derive(Clone, Copy, Debug)]
struct Contact {
    layer: usize,
    cell: usize,
    share: f64,
}

/// The board without the heat, which has to be made again only when a person
/// edits the board.
pub struct BoardModel {
    board: Board,
    /// The corner at the top left, in millimetres.
    origin: [f64; 2],
    /// In millimetres.
    cell: f64,
    /// The copper layers, from the front to the back.
    pub layers: Vec<SharedString>,
    /// By the id of the footprint.
    contacts: HashMap<String, Vec<Contact>>,
}

/// Marks fine places of a layer.
struct Raster {
    columns: usize,
    rows: usize,
    origin: [f64; 2],
    /// Between two places, in millimetres.
    step: f64,
}

impl Raster {
    fn first(&self, place: f64, axis: usize) -> usize {
        ((place - self.origin[axis]) / self.step - 0.5)
            .ceil()
            .max(0.) as usize
    }

    fn middle(&self, index: usize, axis: usize) -> f64 {
        self.origin[axis] + (index as f64 + 0.5) * self.step
    }

    fn shape(&self, shape: &Shape, mut mark: impl FnMut(usize)) {
        // A thin track would fall between two rows of places.
        let reach = if shape.kind == Shape::LINE {
            (self.step as f32 * 0.55 - shape.radius / 2.).max(0.)
        } else {
            0.
        };
        let mut extent = shape.extent();
        extent.grow(reach);
        let [left, top] = extent.min.map(f64::from);
        let [right, bottom] = extent.max.map(f64::from);
        for row in self.first(top, 1)..self.first(bottom, 1).min(self.rows) {
            for column in self.first(left, 0)..self.first(right, 0).min(self.columns) {
                let place = [self.middle(column, 0) as f32, self.middle(row, 1) as f32];
                if shape.distance(place) <= reach {
                    mark(row * self.columns + column);
                }
            }
        }
    }

    /// Fills what is inside of an odd number of the rings.
    fn polygon(&self, rings: &[Vec<[f32; 2]>], mut mark: impl FnMut(usize)) {
        let mut crossings: Vec<Vec<f64>> = vec![Vec::new(); self.rows];
        for ring in rings {
            let next = ring.iter().cycle().skip(1);
            for (start, end) in ring.iter().zip(next) {
                let ([x, y], [end_x, end_y]) = (start.map(f64::from), end.map(f64::from));
                let (top, bottom) = (y.min(end_y), y.max(end_y));
                for row in self.first(top, 1)..self.first(bottom, 1).min(self.rows) {
                    let share = (self.middle(row, 1) - y) / (end_y - y);
                    if let Some(crossings) = crossings.get_mut(row) {
                        crossings.push(x + (end_x - x) * share);
                    }
                }
            }
        }
        for (row, crossings) in crossings.iter_mut().enumerate() {
            crossings.sort_by(f64::total_cmp);
            let (pairs, _) = crossings.as_chunks::<2>();
            for &[left, right] in pairs {
                for column in self.first(left, 0)..self.first(right, 0).min(self.columns) {
                    mark(row * self.columns + column);
                }
            }
        }
    }

    fn geometry(&self, geometry: &Geometry, units: f64, mut mark: impl FnMut(usize)) {
        if let Geometry::Polygon(rings) = geometry {
            let rings: Vec<_> = rings.iter().map(|ring| points_of(ring, units)).collect();
            self.polygon(&rings, mark);
        } else {
            geometry.each_shape(units, |shape| self.shape(&shape, &mut mark));
        }
    }
}

/// The holes of pads and of vias, and the area of a board. KiCad gives each a
/// layer of its canvas.
const PAD_HOLES: u32 = 282;
const VIA_HOLES: u32 = 283;
/// From here on, layers of the canvas are not those of a board.
const FIRST_CANVAS_LAYER: u32 = 100;
/// The copper of pads: one layer of the canvas for each of the board.
const PAD_COPPER: std::ops::Range<u32> = 439..568;

impl BoardModel {
    pub(crate) fn new(scene: &Scene, stackup: &Stackup) -> Result<Self> {
        let units = scene.units_per_mm;
        let mut outline = Vec::new();
        for shape in scene.items.iter().flat_map(|item| &item.shapes) {
            let layer = scene.layers.get(shape.layer);
            if layer.is_some_and(|layer| layer.view_layer == BOARD_AREA)
                && let Geometry::Polygon(rings) = &shape.geometry
            {
                outline.extend(rings.iter().map(|ring| points_of(ring, units)));
            }
        }
        let corners = outline.iter().flatten();
        let extent = engineering_workbench::Extent::of(corners.copied());
        let [width, height] = extent.size().map(f64::from);
        ensure!(
            width.is_finite() && width > 0. && height > 0.,
            "The board needs a closed outline on Edge.Cuts first."
        );
        let cell = (width * height / MOST_CELLS).sqrt().max(SMALLEST_CELL);
        let [columns, rows] = [width, height].map(|side| (side / cell).ceil().max(1.) as usize);
        let origin = extent.min.map(f64::from);
        let coarse = Raster {
            columns,
            rows,
            origin,
            step: cell,
        };
        let fine = Raster {
            columns: columns * FINE,
            rows: rows * FINE,
            origin,
            step: cell / FINE as f64,
        };
        let mut inside = vec![false; columns * rows];
        coarse.polygon(&outline, |cell| inside[cell] = true);
        ensure!(
            inside.contains(&true),
            "The board is too small for a heat map."
        );

        let mut layers: Vec<&str> = Vec::new();
        for layer in &scene.layers {
            if let Some(name) = &layer.board_layer
                && name.ends_with(".Cu")
                && !layers.contains(&name.as_str())
            {
                layers.push(name);
            }
        }
        // A side without any copper has no layer in the scene.
        for (place, name) in [(0, "F.Cu"), (1, "B.Cu")] {
            if !layers.contains(&name) {
                layers.insert(place.min(layers.len()), name);
            }
        }
        layers.sort_by_key(|name| crate::design_canvas::layer_order(name));
        let numbers: Vec<Option<usize>> = scene
            .layers
            .iter()
            .map(|layer| {
                let name = layer.board_layer.as_deref()?;
                let is_copper = match layer.class.as_str() {
                    "Pad" => PAD_COPPER.contains(&layer.view_layer),
                    "Track" | "FilledShape" | "Other" => layer.view_layer < FIRST_CANVAS_LAYER,
                    "Zone" | "Via" => true,
                    _ => false,
                };
                is_copper.then(|| layers.iter().position(|it| *it == name))?
            })
            .collect();

        let mut copper = vec![vec![false; fine.columns * fine.rows]; layers.len()];
        let mut holes = vec![0.; columns * rows];
        let mut contacts: HashMap<String, HashMap<(usize, usize), f64>> = HashMap::new();
        for item in &scene.items {
            for shape in &item.shapes {
                let Some(layer) = scene.layers.get(shape.layer) else {
                    continue;
                };
                if let (PAD_HOLES | VIA_HOLES, Geometry::Disc([x, y, radius])) =
                    (layer.view_layer, &shape.geometry)
                {
                    let place = [*x, *y].map(|side| side / units);
                    let index = [0, 1].map(|axis| ((place[axis] - origin[axis]) / cell).floor());
                    let [column, row] = index;
                    if column < 0. || row < 0. || column as usize >= columns {
                        continue;
                    }
                    let radius = radius / units / 1e3;
                    let wall = std::f64::consts::TAU * radius * PLATING * COPPER;
                    let filling = if layer.view_layer == PAD_HOLES {
                        std::f64::consts::PI * radius * radius * FILLED_HOLE
                    } else {
                        0.
                    };
                    if let Some(hole) = holes.get_mut(row as usize * columns + column as usize) {
                        *hole += wall + filling;
                    }
                    continue;
                }
                let Some(number) = numbers.get(shape.layer).copied().flatten() else {
                    continue;
                };
                // The lines of a copper area only repeat its outline.
                if layer.class == "Zone" && !matches!(shape.geometry, Geometry::Polygon(_)) {
                    continue;
                }
                let mut contact = (layer.class == "Pad")
                    .then_some(item.parent.as_ref())
                    .flatten()
                    .map(|parent| contacts.entry(parent.clone()).or_default());
                let copper = &mut copper[number];
                fine.geometry(&shape.geometry, units, |place| {
                    copper[place] = true;
                    let (row, column) = (place / fine.columns / FINE, place % fine.columns / FINE);
                    let cell = row * columns + column;
                    if let Some(contact) = &mut contact
                        && inside[cell]
                    {
                        *contact.entry((number, cell)).or_default() += 1.;
                    }
                });
            }
        }

        let (thicknesses, gaps) = stackup.thicknesses(layers.len());
        let contacts = contacts.into_iter().map(|(id, places)| {
            let total: f64 = places.values().sum();
            let mut places: Vec<_> = places
                .into_iter()
                .map(|((layer, cell), size)| Contact {
                    layer,
                    cell,
                    share: size / total,
                })
                .collect();
            places.sort_by_key(|contact| (contact.layer, contact.cell));
            (id, places)
        });
        Ok(Self {
            contacts: contacts.collect(),
            board: Board {
                columns,
                rows,
                cell: cell / 1e3,
                inside,
                layers: thicknesses
                    .into_iter()
                    .zip(copper)
                    .map(|(thickness, copper)| BoardLayer { thickness, copper })
                    .collect(),
                gaps,
                holes,
            },
            origin,
            cell,
            layers: layers
                .into_iter()
                .map(|name| name.to_owned().into())
                .collect(),
        })
    }

    #[cfg(test)]
    fn covered(&self, layer: usize) -> f64 {
        let copper = &self.board.layers[layer].copper;
        let count = copper.iter().filter(|copper| **copper).count();
        count as f64 * (self.cell / FINE as f64).powi(2)
    }
}

/// How warm a part gets, in °C: as expected, and with the least cooling that
/// is likely.
#[derive(Clone, Debug, PartialEq)]
pub struct WarmPart {
    pub reference: String,
    pub place: [f32; 2],
    pub board: [f64; 2],
    pub junction: Option<[f64; 2]>,
}

impl WarmPart {
    pub fn warmest(&self) -> [f64; 2] {
        self.junction.unwrap_or(self.board)
    }
}

/// The temperatures of a board.
pub struct HeatMap {
    model: Arc<BoardModel>,
    expected: Solution,
    pub parts: Vec<WarmPart>,
    /// The highest temperature with the least cooling that is likely.
    pub worst: f64,
    /// From the coolest to the warmest place on any layer.
    pub range: [f64; 2],
    pub air: f64,
    pub heat: f64,
}

impl HeatMap {
    pub fn new(
        model: Arc<BoardModel>,
        setup: &HeatSetup,
        components: &[Component],
        last: Option<&HeatMap>,
    ) -> Result<Option<Self>> {
        let mut heated = Vec::new();
        let mut found = Vec::new();
        for (reference, part) in &setup.parts {
            // A part can be gone from the board and come back with an undo.
            let mut named = components.iter().filter(|it| it.reference == *reference);
            let Some(component) = named.next().filter(|_| part.heat > 0.) else {
                continue;
            };
            let contacts = model.contacts.get(&*component.id);
            let contacts = contacts.with_context(|| {
                format!("{reference} has no pads on the board through which its heat could go.")
            })?;
            heated.extend(contacts.iter().map(|contact| Heated {
                layer: contact.layer,
                cell: contact.cell,
                heat: part.heat * contact.share,
            }));
            found.push((component, part, contacts));
        }
        if heated.is_empty() {
            return Ok(None);
        }
        let solve = |cooling: f64, start: Option<&Solution>| {
            let solution =
                model
                    .board
                    .solve(&heated, &setup.around, setup.is_upright, cooling, start);
            solution.context("the temperatures of the board could not be calculated")
        };
        let last = last.filter(|last| Arc::ptr_eq(&last.model, &model));
        let expected = solve(1., last.map(|last| &last.expected))?;
        let doubt = setup.around.flow.doubt();
        let worst = (doubt > 0.)
            .then(|| solve(1. - doubt, Some(&expected)))
            .transpose()?;
        let worst = worst.as_ref().unwrap_or(&expected);
        let warmth = |solution: &Solution, contacts: &[Contact]| -> f64 {
            let warmth = contacts.iter().filter_map(|contact| {
                let layer = solution.layers.get(contact.layer)?;
                Some(layer.get(contact.cell)? * contact.share)
            });
            warmth.sum()
        };
        let parts = found.iter().map(|(component, part, contacts)| {
            let board = [&expected, worst].map(|solution| warmth(solution, contacts));
            WarmPart {
                reference: component.reference.clone(),
                place: component.place(),
                board,
                junction: part
                    .junction_to_board
                    .map(|resistance| board.map(|board| board + resistance * part.heat)),
            }
        });
        let parts = parts.collect();
        let range = |solution: &Solution| {
            let layers = solution.layers.iter();
            let warmth = layers.flat_map(|layer| layer.iter().zip(&model.board.inside));
            let warmth = warmth.filter(|(_, is_inside)| **is_inside);
            warmth.fold(
                [f64::INFINITY, f64::NEG_INFINITY],
                |[low, high], (warm, _)| [low.min(*warm), high.max(*warm)],
            )
        };
        Ok(Some(Self {
            parts,
            range: range(&expected),
            worst: range(worst)[1],
            air: expected.air.temperature,
            heat: heated.iter().map(|heated| heated.heat).sum(),
            expected,
            model: model.clone(),
        }))
    }

    pub fn layers(&self) -> &[SharedString] {
        &self.model.layers
    }

    /// The temperature at a place in millimetres, or nothing beside the board.
    pub fn at(&self, layer: usize, place: [f32; 2]) -> Option<f64> {
        let model = &self.model;
        let [column, row] =
            [0, 1].map(|axis| (f64::from(place[axis]) - model.origin[axis]) / model.cell);
        let board = &model.board;
        let is_beside = column < 0. || row < 0. || column >= board.columns as f64;
        let cell = row as usize * board.columns + column as usize;
        if is_beside || !*board.inside.get(cell)? {
            return None;
        }
        self.expected.layers.get(layer)?.get(cell).copied()
    }

    /// A layer as a picture: the share of the range at each cell.
    pub fn picture(&self, layer: usize) -> Option<HeatPicture> {
        let board = &self.model.board;
        let warmth = self.expected.layers.get(layer)?;
        let [low, high] = self.range;
        let span = (high - low).max(1e-3);
        let mut values: Vec<Option<f32>> = warmth
            .iter()
            .zip(&board.inside)
            .map(|(warm, is_inside)| is_inside.then(|| ((warm - low) / span) as f32))
            .collect();
        // The edge of the board cuts through cells whose middle is outside.
        for _ in 0..2 {
            let before = values.clone();
            for (cell, value) in values.iter_mut().enumerate() {
                if value.is_some() {
                    continue;
                }
                let (row, column) = (cell / board.columns, cell % board.columns);
                let mut near = Vec::new();
                for row in row.saturating_sub(1)..(row + 2).min(board.rows) {
                    for column in column.saturating_sub(1)..(column + 2).min(board.columns) {
                        near.extend(before[row * board.columns + column]);
                    }
                }
                if !near.is_empty() {
                    *value = Some(near.iter().sum::<f32>() / near.len() as f32);
                }
            }
        }
        let cell = self.model.cell as f32;
        Some(HeatPicture {
            columns: board.columns,
            rows: board.rows,
            origin: self.model.origin.map(|side| side as f32),
            size: [board.columns as f32 * cell, board.rows as f32 * cell],
            values: values.into_iter().map(Option::unwrap_or_default).collect(),
            layer: self.model.layers.get(layer)?.clone(),
        })
    }
}

/// The colors of a map, from the coolest to the warmest.
pub const HEAT_COLORS: [[f32; 4]; 7] = [
    [0.1, 0.16, 0.9, 1.],
    [0.05, 0.75, 0.95, 1.],
    [0.1, 0.8, 0.3, 1.],
    [0.95, 0.93, 0.15, 1.],
    [1., 0.58, 0.05, 1.],
    [0.9, 0.12, 0.12, 1.],
    [0.88, 0.1, 0.72, 1.],
];

pub struct HeatPicture {
    pub columns: usize,
    pub rows: usize,
    /// In millimetres.
    pub origin: [f32; 2],
    pub size: [f32; 2],
    /// From 0 to 1, row by row.
    pub values: Vec<f32>,
    /// The copper layer that it shows.
    pub layer: SharedString,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A board of 40 × 20 mm: a copper area on the back, and a part with one
    /// pad on the front, whose hole goes through.
    fn scene() -> Scene {
        let layer = |name: Option<&str>, view: u32, class: &str| {
            json!({
                "board_layer": name,
                "view_layer": view,
                "class": class,
                "color": [1., 1., 1., 1.],
            })
        };
        let scene = json!({
            "units_per_mm": 1.0,
            "background": [0., 0., 0., 1.],
            "layers": [
                layer(None, 305, "Other"),
                layer(Some("B.Cu"), 312, "Zone"),
                layer(Some("B.Cu"), 2, "Zone"),
                layer(Some("F.Cu"), 0, "Track"),
                layer(Some("F.Cu"), 439, "Pad"),
                layer(None, 282, "Pad"),
                layer(Some("F.Cu"), 128, "Track"),
            ],
            "items": [
                { "id": null, "shapes": [
                    [0, 0.0, "polygon", [[10, 10, 50, 10, 50, 30, 10, 30]]],
                    [1, 0.0, "polygon", [[10, 10, 50, 10, 50, 30, 10, 30], [40, 15, 45, 15, 45, 20, 40, 20]]],
                    [2, 0.0, "line", 40, 15, 45, 20, 3],
                    [3, 0.0, "line", 20, 20, 30, 20, 1],
                    [6, 5.0, "line", 10, 12, 50, 12, 3],
                ]},
                { "id": "pad", "parent": "part", "shapes": [
                    [4, 1.0, "rect", 20, 20, 4, 2, 0, 0.0],
                    [5, 1.0, "disc", 20, 20, 0.5],
                ]},
            ],
        });
        serde_json::from_str(&scene.to_string()).unwrap()
    }

    fn stackup(text: &str) -> Stackup {
        Stackup {
            report: text.into(),
        }
    }

    fn component() -> Component {
        serde_json::from_value(json!({
            "id": "part", "reference": "U1", "value": "Chip", "x": 20e6, "y": 20e6
        }))
        .unwrap()
    }

    #[test]
    fn test_the_model_has_the_copper_of_the_board() {
        let model = BoardModel::new(&scene(), &stackup("")).unwrap();
        assert_eq!(model.layers, ["F.Cu", "B.Cu"]);
        assert_eq!((model.board.columns, model.board.rows), (100, 50));
        // The track reaches half its width beyond its ends, and the pad covers
        // a part of it.
        let front = 8. + 8. + std::f64::consts::PI / 8.;
        let is_near = |value: f64, wanted: f64| (value - wanted).abs() < wanted * 0.03;
        assert!(is_near(model.covered(0), front), "{}", model.covered(0));
        assert!(is_near(model.covered(1), 775.), "{}", model.covered(1));
        assert!(model.board.is_valid());
        let metal: f64 = model.board.holes.iter().sum();
        let radius = 0.5e-3;
        let wanted = std::f64::consts::PI * radius * (2. * PLATING * COPPER + radius * FILLED_HOLE);
        assert!(is_near(metal, wanted));
        let contacts = &model.contacts["part"];
        assert!((contacts.iter().map(|it| it.share).sum::<f64>() - 1.).abs() < 1e-9);
        assert!(contacts.iter().all(|contact| contact.layer == 0));
    }

    #[test]
    fn test_a_board_without_an_outline_is_refused() {
        let mut scene = scene();
        scene.items.remove(0);
        assert!(BoardModel::new(&scene, &stackup("")).is_err());
    }

    #[test]
    fn test_reads_the_layers_of_a_stackup() {
        let report = concat!(
            "layer \"F.Mask\" type \"Top Solder Mask\" Thickness 0.01 mm\n",
            "layer \"F.Cu\" type \"copper\" Thickness 0.07 mm\n",
            "layer \"Dielectric 1\" type \"prepreg\"\n",
            "  sublayer \"1/2\" Thickness 0.1 mm Material \"FR4\"\n",
            "  sublayer \"2/2\" Thickness 0.2 mm Material \"FR4\"\n",
            "layer \"In1.Cu\" type \"copper\" Thickness 0.035 mm\n",
            "layer \"Dielectric 2\" type \"core\"\n",
            "  sublayer \"1/1\" Thickness 1.1 mm Material \"FR4\"\n",
            "layer \"B.Cu\" type \"copper\" Thickness 0.07 mm\n",
            "layer \"B.Mask\" type \"Bottom Solder Mask\" Thickness 0.01 mm\n",
        );
        let (copper, gaps) = stackup(report).thicknesses(3);
        let rounded = |values: Vec<f64>| -> Vec<i64> {
            values.iter().map(|it| (it * 1e6).round() as i64).collect()
        };
        assert_eq!(rounded(copper), [70, 35, 70]);
        assert_eq!(rounded(gaps), [300, 1100]);
        let (copper, gaps) = stackup("nothing").thicknesses(2);
        assert_eq!((rounded(copper), rounded(gaps)), (vec![35, 35], vec![1510]));
    }

    #[test]
    fn test_a_part_warms_the_board_around_it() {
        let model = Arc::new(BoardModel::new(&scene(), &stackup("")).unwrap());
        let mut setup = HeatSetup::default();
        let components = [component()];
        let solve = |setup: &HeatSetup, last: Option<&HeatMap>| {
            HeatMap::new(model.clone(), setup, &components, last).unwrap()
        };
        assert!(solve(&setup, None).is_none());
        let part = PartHeat {
            heat: 0.5,
            junction_to_board: Some(20.),
        };
        setup.parts.insert("U1".into(), part);
        setup.parts.insert("U2".into(), part);
        let map = solve(&setup, None).unwrap();
        assert_eq!((map.parts.len(), map.heat.round()), (1, 1.));
        let part = &map.parts[0];
        let [expected, worst] = part.board;
        assert!(worst > expected && expected > 60. && map.worst >= worst);
        assert_eq!(part.junction.unwrap()[0], expected + 10.);
        let beside = map.at(0, [48., 12.]).unwrap();
        assert!(beside > map.air + 5. && beside < expected - 5.);
        assert!(map.at(0, [51., 12.]).is_none() && map.at(0, [9., 12.]).is_none());

        let picture = map.picture(0).unwrap();
        let most = picture.values.iter().copied().fold(0., f32::max);
        assert!(most > 0.9 && most <= 1., "{most}");
        assert_eq!(picture.size, [40., 20.]);

        setup.around.flow = engineering_heat::Flow::Moving;
        let cooled = solve(&setup, Some(&map)).unwrap();
        assert!(cooled.parts[0].board[0] < expected - 5.);
    }

    #[test]
    fn test_the_heat_is_kept_beside_the_board() {
        let folder = tempfile::tempdir().unwrap();
        let board = folder.path().join("a.kicad_pcb");
        let mut setup = HeatSetup::read(&board).unwrap();
        assert_eq!(setup, HeatSetup::default());
        setup.limit = 70.;
        let heat = PartHeat {
            heat: 1.5,
            junction_to_board: None,
        };
        setup.parts.insert("U1".into(), heat);
        setup.write(&board).unwrap();
        assert!(folder.path().join("a.board-heat").is_file());
        assert_eq!(HeatSetup::read(&board).unwrap(), setup);
        std::fs::write(HeatSetup::file(&board), "{ \"version\": 2 }").unwrap();
        assert!(HeatSetup::read(&board).is_err());
    }
}
