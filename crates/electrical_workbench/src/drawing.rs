use std::{fmt, ops::Range};

use engineering_workbench::Extent;
use gpui::SharedString;
use serde::{
    Deserialize, Deserializer,
    de::{Error as _, IgnoredAny, SeqAccess, Visitor},
};

/// Shapes smaller than this many pixels are left out, because on a large
/// board they are most of the shapes and add nothing that can be seen.
const SMALLEST_SHAPE: f32 = 0.75;
/// Text is left out as a whole below this width of its strokes, in pixels.
/// Judging each stroke by its length would leave broken letters.
const THINNEST_TEXT: f32 = 0.3;

/// The shapes of a board or a schematic sheet, in millimetres and ready for
/// the graphics card.
#[derive(Debug, Default, Deserialize)]
#[serde(from = "Scene")]
pub struct Drawing {
    pub background: [f32; 4],
    /// From the bottom to the top.
    pub layers: Vec<Layer>,
    pub shapes: Vec<Shape>,
    /// The corners of the triangles that fill the polygons.
    pub corners: Vec<[f32; 2]>,
    /// The part of the drawing that a view shows first.
    pub extent: Option<Extent>,
    /// The part of the drawing that holds something.
    pub content: Option<Extent>,
    /// The items of a schematic sheet. The engine finds those of a board.
    sheet_items: Vec<SheetItem>,
}

#[derive(Debug)]
struct SheetItem {
    id: SharedString,
    shapes: Vec<Shape>,
    corners: Vec<[f32; 2]>,
    extent: Extent,
}

impl SheetItem {
    fn distance(&self, position: [f32; 2]) -> f32 {
        let (triangles, _) = self.corners.as_chunks::<3>();
        if triangles
            .iter()
            .any(|triangle| is_in_triangle(position, triangle))
        {
            return 0.;
        }
        self.shapes
            .iter()
            .map(|shape| shape.distance(position))
            .fold(f32::INFINITY, f32::min)
    }
}

/// What the layer of a route shows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum LayerRole {
    #[default]
    Usual,
    /// Copper that breaks a rule.
    Collision,
    /// Tracks as they were before the route moved them.
    Replaced,
}

#[derive(Debug, PartialEq)]
pub struct Layer {
    pub role: LayerRole,
    /// The board layer, unless the shapes belong to no single one.
    pub name: Option<SharedString>,
    /// Whether it holds only the names of nets and pads, whose color is not
    /// that of the board layer.
    pub is_names: bool,
    /// Whether it holds only text, which can have a color of its own.
    pub is_text: bool,
    /// Whether it is the area of the board.
    pub is_board_area: bool,
    pub color: [f32; 4],
    /// In the order in which they appear while zooming in.
    pub shapes: Range<usize>,
    pub corners: Range<usize>,
}

/// Matches `Shape` in `canvas.metal`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Shape {
    /// The start of a line, or the center.
    pub origin: [f32; 2],
    /// The end of a line, the start of an arc from its center, or the size of
    /// a rectangle.
    pub first: [f32; 2],
    /// The end of an arc from its center.
    pub second: [f32; 2],
    /// The radius, or the width of a line.
    pub radius: f32,
    /// The width of an arc or a ring, or the angle of a rectangle.
    pub extra: f32,
    /// The pixels per millimetre above which the shape appears.
    pub shown_from: f32,
    pub kind: u32,
}

impl Shape {
    pub const LINE: u32 = 0;
    pub const ARC: u32 = 1;
    pub const DISC: u32 = 2;
    pub const RING: u32 = 3;
    pub const RECTANGLE: u32 = 4;
    /// Marks a point, at the same size on the screen at every zoom.
    pub const CROSS: u32 = 5;

    fn line(start: [f32; 2], end: [f32; 2], width: f32) -> Self {
        Self {
            origin: start,
            first: end,
            radius: width,
            kind: Self::LINE,
            ..Self::default()
        }
    }

    /// How far a point is from the shape, or zero inside it. `canvas.metal`
    /// draws the same outlines.
    pub fn distance(&self, position: [f32; 2]) -> f32 {
        let offset = minus(position, self.origin);
        let distance = match self.kind {
            Self::LINE => {
                let along = minus(self.first, self.origin);
                let squared = along[0] * along[0] + along[1] * along[1];
                let share = if squared > 0. {
                    ((offset[0] * along[0] + offset[1] * along[1]) / squared).clamp(0., 1.)
                } else {
                    0.
                };
                length(minus(offset, along.map(|side| side * share))) - self.radius / 2.
            }
            Self::RECTANGLE => {
                let (sin, cos) = self.extra.sin_cos();
                let past_x = (offset[0] * cos + offset[1] * sin).abs() - self.first[0] / 2.;
                let past_y = (offset[1] * cos - offset[0] * sin).abs() - self.first[1] / 2.;
                length([past_x.max(0.), past_y.max(0.)])
            }
            Self::DISC => length(offset) - self.radius,
            Self::CROSS => length(offset),
            _ => {
                let turn = |from: [f32; 2], to: [f32; 2]| {
                    (to[1].atan2(to[0]) - from[1].atan2(from[0])).rem_euclid(std::f32::consts::TAU)
                };
                let is_beside = self.kind == Self::RING
                    || turn(self.first, offset) <= turn(self.first, self.second);
                let from_middle = if is_beside {
                    (length(offset) - self.radius).abs()
                } else {
                    length(minus(offset, self.first)).min(length(minus(offset, self.second)))
                };
                from_middle - self.extra / 2.
            }
        };
        distance.max(0.)
    }

    pub fn extent(&self) -> Extent {
        let [x, y] = self.origin;
        match self.kind {
            Self::LINE => {
                let mut extent = Extent::of([self.origin, self.first]);
                extent.grow(self.radius / 2.);
                extent
            }
            Self::RECTANGLE => {
                let (sin, cos) = self.extra.sin_cos();
                let [width, height] = self.first.map(|side| side / 2.);
                let half_width = (width * cos).abs() + (height * sin).abs();
                let half_height = (width * sin).abs() + (height * cos).abs();
                Extent {
                    min: [x - half_width, y - half_height],
                    max: [x + half_width, y + half_height],
                }
            }
            kind => {
                let mut extent = Extent::of([self.origin]);
                extent.grow(if kind == Self::DISC {
                    self.radius
                } else {
                    self.radius + self.extra / 2.
                });
                extent
            }
        }
    }
}

fn minus(left: [f32; 2], right: [f32; 2]) -> [f32; 2] {
    [left[0] - right[0], left[1] - right[1]]
}

fn length([x, y]: [f32; 2]) -> f32 {
    x.hypot(y)
}

fn is_in_triangle(position: [f32; 2], [a, b, c]: &[[f32; 2]; 3]) -> bool {
    let side = |from: &[f32; 2], to: &[f32; 2]| {
        let (along, offset) = (minus(*to, *from), minus(position, *from));
        along[0] * offset[1] - along[1] * offset[0]
    };
    let sides = [side(a, b), side(b, c), side(c, a)];
    sides.iter().all(|side| *side >= 0.) || sides.iter().all(|side| *side <= 0.)
}

/// The reply to Kelvin's `scene` command, which describes the format.
#[derive(Deserialize)]
pub(crate) struct Scene {
    pub units_per_mm: f64,
    background: [f32; 4],
    page: Option<[f64; 2]>,
    pub layers: Vec<SceneLayer>,
    pub items: Vec<SceneItem>,
}

/// The view layer that holds the area of a board, without its cutouts.
pub(crate) const BOARD_AREA: u32 = 305;

#[derive(Deserialize)]
pub(crate) struct SceneLayer {
    pub board_layer: Option<String>,
    /// What KiCad calls a layer of its canvas.
    #[serde(default)]
    pub view_layer: u32,
    #[serde(default)]
    pub class: String,
    color: [f32; 4],
}

#[derive(Deserialize)]
pub(crate) struct SceneItem {
    pub id: Option<String>,
    /// The footprint that a pad belongs to.
    #[serde(default)]
    pub parent: Option<String>,
    pub shapes: Vec<SceneShape>,
}

pub(crate) struct SceneShape {
    pub layer: usize,
    shown_from: f32,
    pub geometry: Geometry,
}

pub(crate) enum Geometry {
    Line([f64; 5]),
    Arc([f64; 8]),
    Disc([f64; 3]),
    Ring([f64; 4]),
    Rectangle([f64; 6]),
    Polygon(Vec<Vec<f64>>),
    Polyline(Vec<f64>, f64),
    Cross([f64; 2]),
    Unsupported,
}

/// Points in millimetres, from numbers in the units of a scene.
pub(crate) fn points_of(numbers: &[f64], units: f64) -> Vec<[f32; 2]> {
    let (pairs, _) = numbers.as_chunks::<2>();
    let pairs = pairs.iter();
    pairs
        .map(|pair| pair.map(|side| (side / units) as f32))
        .collect()
}

impl Geometry {
    /// The shapes in millimetres. A polygon has none, and has to be filled.
    pub fn each_shape(&self, units: f64, mut push: impl FnMut(Shape)) {
        let millimetres = |length: f64| (length / units) as f32;
        let point = |x: f64, y: f64| [millimetres(x), millimetres(y)];
        match self {
            &Geometry::Line([start_x, start_y, end_x, end_y, width]) => push(Shape::line(
                point(start_x, start_y),
                point(end_x, end_y),
                millimetres(width),
            )),
            &Geometry::Arc([x, y, radius, start_x, start_y, end_x, end_y, width]) => push(Shape {
                origin: point(x, y),
                first: point(start_x - x, start_y - y),
                second: point(end_x - x, end_y - y),
                radius: millimetres(radius),
                extra: millimetres(width),
                kind: Shape::ARC,
                ..Shape::default()
            }),
            &Geometry::Disc([x, y, radius]) => push(Shape {
                origin: point(x, y),
                radius: millimetres(radius),
                kind: Shape::DISC,
                ..Shape::default()
            }),
            &Geometry::Ring([x, y, radius, width]) => push(Shape {
                origin: point(x, y),
                radius: millimetres(radius),
                extra: millimetres(width),
                kind: Shape::RING,
                ..Shape::default()
            }),
            &Geometry::Rectangle([x, y, width, height, radius, angle]) => push(Shape {
                origin: point(x, y),
                first: point(width, height),
                radius: millimetres(radius),
                extra: angle as f32,
                kind: Shape::RECTANGLE,
                ..Shape::default()
            }),
            Geometry::Polyline(numbers, width) => {
                for &[start, end] in points_of(numbers, units).array_windows::<2>() {
                    push(Shape::line(start, end, millimetres(*width)));
                }
            }
            &Geometry::Cross([x, y]) => push(Shape {
                origin: point(x, y),
                kind: Shape::CROSS,
                ..Shape::default()
            }),
            Geometry::Polygon(_) | Geometry::Unsupported => {}
        }
    }
}

impl<'de> Deserialize<'de> for SceneShape {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(SceneShapeVisitor)
    }
}

struct SceneShapeVisitor;

impl<'de> Visitor<'de> for SceneShapeVisitor {
    type Value = SceneShape;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("[layer, pixels per mm, kind, numbers...]")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<SceneShape, A::Error> {
        let layer = next(&mut sequence)?;
        let shown_from = next(&mut sequence)?;
        let kind: &str = next(&mut sequence)?;
        let geometry = match kind {
            "line" => Geometry::Line(numbers(&mut sequence)?),
            "arc" => Geometry::Arc(numbers(&mut sequence)?),
            "disc" => Geometry::Disc(numbers(&mut sequence)?),
            "ring" => Geometry::Ring(numbers(&mut sequence)?),
            "rect" => Geometry::Rectangle(numbers(&mut sequence)?),
            "polygon" => Geometry::Polygon(next(&mut sequence)?),
            "polyline" => Geometry::Polyline(next(&mut sequence)?, next(&mut sequence)?),
            "cross" => Geometry::Cross(numbers(&mut sequence)?),
            _ => {
                while sequence.next_element::<IgnoredAny>()?.is_some() {}
                Geometry::Unsupported
            }
        };
        Ok(SceneShape {
            layer,
            shown_from,
            geometry,
        })
    }
}

fn next<'de, T: Deserialize<'de>, A: SeqAccess<'de>>(sequence: &mut A) -> Result<T, A::Error> {
    sequence
        .next_element()?
        .ok_or_else(|| A::Error::custom("a shape ends too early"))
}

fn numbers<'de, const COUNT: usize, A: SeqAccess<'de>>(
    sequence: &mut A,
) -> Result<[f64; COUNT], A::Error> {
    let mut numbers = [0.; COUNT];
    for number in &mut numbers {
        *number = next(sequence)?;
    }
    Ok(numbers)
}

#[derive(Default)]
struct LayerShapes {
    shapes: Vec<Shape>,
    corners: Vec<[f32; 2]>,
    extent: Option<Extent>,
    has_always_shown: bool,
}

impl LayerShapes {
    fn push(&mut self, mut shape: Shape, shown_from: f32, is_text: bool) -> Shape {
        let extent = shape.extent();
        self.include(extent);
        let smallest = if shape.kind == Shape::CROSS {
            0.
        } else if is_text && shape.kind == Shape::LINE && shape.radius > 0. {
            THINNEST_TEXT / shape.radius
        } else {
            let [width, height] = extent.size();
            SMALLEST_SHAPE / width.max(height)
        };
        shape.shown_from = shown_from.max(smallest);
        self.shapes.push(shape);
        shape
    }

    fn include(&mut self, extent: Extent) {
        self.extent = Some(match self.extent {
            Some(current) => current.joined(extent),
            None => extent,
        });
    }

    fn fill(&mut self, rings: &[Vec<[f32; 2]>]) {
        let mut hole_starts = Vec::new();
        let mut points = Vec::new();
        for (index, ring) in rings.iter().enumerate() {
            if index > 0 {
                hole_starts.push(points.len());
            }
            points.extend_from_slice(ring);
        }
        if points.len() < 3 {
            return;
        }
        self.include(Extent::of(points.iter().copied()));
        match earcutr::earcut(points.as_flattened(), &hole_starts, 2) {
            Ok(corners) => self.corners.extend(
                corners
                    .into_iter()
                    .filter_map(|corner| points.get(corner).copied()),
            ),
            Err(error) => log::warn!("a polygon cannot be filled: {error:?}"),
        }
    }
}

impl From<Scene> for Drawing {
    fn from(scene: Scene) -> Self {
        let units = scene.units_per_mm;

        let mut layers: Vec<LayerShapes> = Vec::new();
        layers.resize_with(scene.layers.len(), LayerShapes::default);
        let mut sheet_items = Vec::new();
        for item in &scene.items {
            let is_on_sheet = scene.page.is_some() && item.id.is_some();
            let mut item_shapes = Vec::new();
            let mut item_corners = Vec::new();
            for shape in &item.shapes {
                let (Some(layer), Some(description)) =
                    (layers.get_mut(shape.layer), scene.layers.get(shape.layer))
                else {
                    log::warn!("a shape names the missing layer {}", shape.layer);
                    continue;
                };
                layer.has_always_shown |= shape.shown_from <= 0.;
                // The engine gives a zoom only to the names of nets and pads.
                let is_text =
                    shape.shown_from > 0. || matches!(description.class.as_str(), "Text" | "Field");
                let push = |geometry| {
                    let pushed = layer.push(geometry, shape.shown_from, is_text);
                    if is_on_sheet {
                        item_shapes.push(pushed);
                    }
                };
                match &shape.geometry {
                    Geometry::Polygon(rings) => {
                        let rings: Vec<_> =
                            rings.iter().map(|ring| points_of(ring, units)).collect();
                        let first_corner = layer.corners.len();
                        layer.fill(&rings);
                        if is_on_sheet {
                            item_corners.extend_from_slice(
                                layer.corners.get(first_corner..).unwrap_or_default(),
                            );
                        }
                    }
                    geometry => geometry.each_shape(units, push),
                }
            }
            if let Some(id) = &item.id
                && is_on_sheet
                && let Some(extent) = item_shapes
                    .iter()
                    .map(Shape::extent)
                    .chain(
                        (!item_corners.is_empty())
                            .then(|| Extent::of(item_corners.iter().copied())),
                    )
                    .reduce(Extent::joined)
            {
                sheet_items.push(SheetItem {
                    id: id.clone().into(),
                    shapes: item_shapes,
                    corners: item_corners,
                    extent,
                });
            }
        }

        let outline = scene
            .layers
            .iter()
            .zip(&layers)
            .filter(|(layer, _)| layer.board_layer.as_deref() == Some("Edge.Cuts"))
            .filter_map(|(_, shapes)| shapes.extent)
            .reduce(Extent::joined);
        let page = scene.page.map(|[width, height]| Extent {
            min: [0.; 2],
            max: [width, height].map(|side| (side / units) as f32),
        });
        let content = layers
            .iter()
            .filter_map(|layer| layer.extent)
            .reduce(Extent::joined);

        let mut drawing = Drawing {
            background: scene.background,
            extent: page.or(outline).or(content),
            content,
            sheet_items,
            ..Drawing::default()
        };
        for (layer, mut shapes) in scene.layers.iter().zip(layers) {
            shapes
                .shapes
                .sort_by(|left, right| left.shown_from.total_cmp(&right.shown_from));
            let first_shape = drawing.shapes.len();
            let first_corner = drawing.corners.len();
            drawing.shapes.append(&mut shapes.shapes);
            drawing.corners.append(&mut shapes.corners);
            drawing.layers.push(Layer {
                role: match layer.class.as_str() {
                    "Collision" => LayerRole::Collision,
                    "Replaced" => LayerRole::Replaced,
                    _ => LayerRole::Usual,
                },
                name: layer.board_layer.clone().map(Into::into),
                is_names: !shapes.has_always_shown,
                is_text: matches!(layer.class.as_str(), "Text" | "Field"),
                is_board_area: layer.view_layer == BOARD_AREA,
                color: layer.color,
                shapes: first_shape..drawing.shapes.len(),
                corners: first_corner..drawing.corners.len(),
            });
        }
        drawing
    }
}

impl Drawing {
    /// Lines of one pixel, in millimetres.
    pub fn of_lines(lines: impl Iterator<Item = [[f32; 2]; 2]>, color: [f32; 4]) -> Self {
        let shapes: Vec<_> = lines
            .map(|[start, end]| Shape::line(start, end, 0.))
            .collect();
        Self {
            layers: vec![Layer {
                role: LayerRole::Usual,
                name: None,
                is_names: false,
                is_text: false,
                is_board_area: false,
                color,
                shapes: 0..shapes.len(),
                corners: 0..0,
            }],
            shapes,
            ..Self::default()
        }
    }

    /// The shapes of a layer that show at a zoom, which come first in it.
    pub fn visible_shapes(&self, layer: &Layer, pixels_per_millimetre: f32) -> Range<usize> {
        let shapes = self.shapes.get(layer.shapes.clone()).unwrap_or_default();
        let count = shapes.partition_point(|shape| shape.shown_from <= pixels_per_millimetre);
        layer.shapes.start..layer.shapes.start + count
    }

    /// Whether a point is on something that the drawing shows.
    pub fn is_hit(&self, position: [f32; 2], reach: f32) -> bool {
        let (triangles, _) = self.corners.as_chunks::<3>();
        self.shapes
            .iter()
            .any(|shape| shape.distance(position) <= reach)
            || triangles
                .iter()
                .any(|triangle| is_in_triangle(position, triangle))
    }

    #[cfg(test)]
    pub fn sheet_item_count(&self) -> usize {
        self.sheet_items.len()
    }

    pub fn has_sheet_item(&self, id: &SharedString) -> bool {
        self.sheet_items.iter().any(|item| item.id == *id)
    }

    /// The items of a sheet that a click hits, with the best match first: the
    /// closest, and among equals the smallest.
    pub fn sheet_items_at(&self, position: [f32; 2], reach: f32) -> Vec<SharedString> {
        let mut hits: Vec<_> = self
            .sheet_items
            .iter()
            .filter_map(|item| {
                let distance = item.distance(position);
                let [width, height] = item.extent.size();
                (distance <= reach).then_some((distance, width * height, &item.id))
            })
            .collect();
        hits.sort_by(|left, right| left.0.total_cmp(&right.0).then(left.1.total_cmp(&right.1)));
        hits.into_iter().map(|(_, _, id)| id.clone()).collect()
    }

    /// Recolors the drawing of selected items so that they stand out.
    pub fn into_highlight(mut self) -> Self {
        const ON_DARK: ([f32; 3], f32) = ([1., 1., 1.], 0.6);
        const ON_LIGHT: ([f32; 3], f32) = ([0.1, 0.45, 1.], 1.);
        let [red, green, blue, _] = self.background;
        let (tint, share) = if red + green + blue > 1.5 {
            ON_LIGHT
        } else {
            ON_DARK
        };
        for layer in &mut self.layers {
            for (channel, tint) in layer.color.iter_mut().zip(tint) {
                *channel += (tint - *channel) * share;
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn drawing(layers: serde_json::Value, shapes: serde_json::Value) -> Drawing {
        let scene = json!({
            "units_per_mm": 1000.0,
            "background": [0.0, 0.0, 0.0, 1.0],
            "layers": layers,
            "items": [{ "id": null, "shapes": shapes }],
        });
        serde_json::from_str(&scene.to_string()).unwrap()
    }

    #[test]
    fn test_shapes_are_grouped_by_layer_and_appear_while_zooming_in() {
        let color = [1.0, 0.0, 0.0, 1.0];
        let drawing = drawing(
            json!([{ "color": color, "class": "Track" }, { "color": color, "class": "Text" }]),
            json!([
                [1, 0.0, "line", 0, 0, 5000, 0, 100],
                [0, 50.0, "disc", 1000, 1000, 500],
                [0, 0.0, "line", 0, 0, 10000, 0, 200],
                [0, 0.0, "hologram", 1, [2], "three"],
            ]),
        );
        let [tracks, text] = drawing.layers.as_slice() else {
            panic!("expected two layers");
        };
        assert_eq!(drawing.visible_shapes(tracks, 0.01).len(), 0);
        let visible = drawing.visible_shapes(tracks, 10.);
        assert_eq!(drawing.shapes[visible][0].first, [10., 0.]);
        assert_eq!(drawing.visible_shapes(tracks, 60.).len(), 2);
        assert_eq!(drawing.visible_shapes(text, 2.9).len(), 0);
        assert_eq!(drawing.visible_shapes(text, 3.1).len(), 1);
    }

    #[test]
    fn test_a_click_on_a_sheet_finds_the_closest_and_smallest_item() {
        let scene = json!({
            "units_per_mm": 1.0,
            "background": [1.0, 1.0, 1.0, 1.0],
            "page": [100, 100],
            "layers": [{ "color": [0.0, 0.0, 0.0, 1.0] }],
            "items": [
                { "id": null, "shapes": [[0, 0.0, "line", 0, 5, 100, 5, 1]] },
                { "id": "sheet", "shapes": [[0, 0.0, "polygon", [[0, 0, 50, 0, 50, 50, 0, 50]]]] },
                { "id": "wire", "shapes": [[0, 0.0, "line", 10, 10, 20, 10, 0]] },
                { "id": "arc", "shapes": [[0, 0.0, "arc", 80, 80, 10, 90, 80, 70, 80, 0]] },
            ],
        });
        let drawing: Drawing = serde_json::from_str(&scene.to_string()).unwrap();
        assert_eq!(drawing.sheet_items_at([15., 10.], 1.), ["wire", "sheet"]);
        assert_eq!(drawing.sheet_items_at([15., 10.5], 1.), ["sheet", "wire"]);
        assert_eq!(drawing.sheet_items_at([80., 90.5], 1.), ["arc"]);
        assert!(drawing.sheet_items_at([80., 70.], 1.).is_empty());
        assert!(drawing.sheet_items_at([60., 5.], 1.).is_empty());
    }

    #[test]
    fn test_polygons_are_filled_around_their_holes() {
        let square = [0, 0, 4000, 0, 4000, 4000, 0, 4000];
        let hole = [1000, 1000, 3000, 1000, 3000, 3000, 1000, 3000];
        let drawing = drawing(
            json!([{ "color": [1.0, 1.0, 1.0, 1.0] }]),
            json!([[0, 0.0, "polygon", [square, hole]]]),
        );
        let (triangles, rest) = drawing.corners.as_chunks::<3>();
        assert!(rest.is_empty());
        let area: f32 = triangles
            .iter()
            .map(|[a, b, c]| {
                ((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])).abs() / 2.
            })
            .sum();
        assert!((area - 12.).abs() < 1e-4, "{area}");
    }

    #[test]
    fn test_the_first_view_shows_the_board_outline() {
        let color = [1.0, 1.0, 1.0, 1.0];
        let layers = json!([
            { "color": color, "board_layer": "Edge.Cuts" },
            { "color": color, "board_layer": "Cmts.User" },
        ]);
        let note = json!([1, 0.0, "line", 0, 0, 900000, 0, 0]);
        let edge = json!([0, 0.0, "rect", 5000, 5000, 10000, 4000, 0, 0.0]);
        let both = drawing(layers.clone(), json!([note, edge]));
        let extent = both.extent.unwrap();
        assert_eq!((extent.min, extent.max), ([0., 3.], [10., 7.]));
        let only_note = drawing(layers, json!([note]));
        assert_eq!(only_note.extent.unwrap().size(), [900., 0.]);
    }
}
