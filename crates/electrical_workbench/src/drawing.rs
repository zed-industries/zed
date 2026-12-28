use std::{fmt, ops::Range};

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
}

#[derive(Debug, PartialEq)]
pub struct Layer {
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

    fn extent(&self) -> Extent {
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Extent {
    pub min: [f32; 2],
    pub max: [f32; 2],
}

impl Extent {
    fn of(points: impl IntoIterator<Item = [f32; 2]>) -> Self {
        let mut extent = Self {
            min: [f32::INFINITY; 2],
            max: [f32::NEG_INFINITY; 2],
        };
        for [x, y] in points {
            extent.min = [extent.min[0].min(x), extent.min[1].min(y)];
            extent.max = [extent.max[0].max(x), extent.max[1].max(y)];
        }
        extent
    }

    fn grow(&mut self, by: f32) {
        self.min = self.min.map(|side| side - by);
        self.max = self.max.map(|side| side + by);
    }

    fn joined(self, other: Self) -> Self {
        Self::of([self.min, self.max, other.min, other.max])
    }

    pub fn size(&self) -> [f32; 2] {
        [self.max[0] - self.min[0], self.max[1] - self.min[1]]
    }
}

/// The reply to Kelvin's `scene` command, which describes the format.
#[derive(Deserialize)]
struct Scene {
    units_per_mm: f64,
    background: [f32; 4],
    page: Option<[f64; 2]>,
    layers: Vec<SceneLayer>,
    items: Vec<SceneItem>,
}

#[derive(Deserialize)]
struct SceneLayer {
    board_layer: Option<String>,
    #[serde(default)]
    class: String,
    color: [f32; 4],
}

#[derive(Deserialize)]
struct SceneItem {
    shapes: Vec<SceneShape>,
}

struct SceneShape {
    layer: usize,
    shown_from: f32,
    geometry: Geometry,
}

enum Geometry {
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
}

impl LayerShapes {
    fn push(&mut self, mut shape: Shape, shown_from: f32, is_text: bool) {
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
        let millimetres = |units: f64| (units / scene.units_per_mm) as f32;
        let point = |x: f64, y: f64| [millimetres(x), millimetres(y)];
        let points = |numbers: &[f64]| -> Vec<[f32; 2]> {
            let (pairs, _) = numbers.as_chunks::<2>();
            pairs.iter().map(|&[x, y]| point(x, y)).collect()
        };

        let mut layers: Vec<LayerShapes> = Vec::new();
        layers.resize_with(scene.layers.len(), LayerShapes::default);
        for shape in scene.items.iter().flat_map(|item| &item.shapes) {
            let (Some(layer), Some(description)) =
                (layers.get_mut(shape.layer), scene.layers.get(shape.layer))
            else {
                log::warn!("a shape names the missing layer {}", shape.layer);
                continue;
            };
            // The engine gives a zoom only to the names of nets and pads.
            let is_text =
                shape.shown_from > 0. || matches!(description.class.as_str(), "Text" | "Field");
            let mut push = |geometry| layer.push(geometry, shape.shown_from, is_text);
            match &shape.geometry {
                &Geometry::Line([start_x, start_y, end_x, end_y, width]) => push(Shape::line(
                    point(start_x, start_y),
                    point(end_x, end_y),
                    millimetres(width),
                )),
                &Geometry::Arc([x, y, radius, start_x, start_y, end_x, end_y, width]) => {
                    push(Shape {
                        origin: point(x, y),
                        first: point(start_x - x, start_y - y),
                        second: point(end_x - x, end_y - y),
                        radius: millimetres(radius),
                        extra: millimetres(width),
                        kind: Shape::ARC,
                        ..Shape::default()
                    })
                }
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
                Geometry::Polygon(rings) => {
                    let rings: Vec<_> = rings.iter().map(|ring| points(ring)).collect();
                    layer.fill(&rings);
                }
                Geometry::Polyline(numbers, width) => {
                    for &[start, end] in points(numbers).array_windows::<2>() {
                        push(Shape::line(start, end, millimetres(*width)));
                    }
                }
                &Geometry::Cross([x, y]) => push(Shape {
                    origin: point(x, y),
                    kind: Shape::CROSS,
                    ..Shape::default()
                }),
                Geometry::Unsupported => {}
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
            max: point(width, height),
        });
        let everything = || {
            layers
                .iter()
                .filter_map(|layer| layer.extent)
                .reduce(Extent::joined)
        };

        let mut drawing = Drawing {
            background: scene.background,
            extent: page.or(outline).or_else(everything),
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
                color: layer.color,
                shapes: first_shape..drawing.shapes.len(),
                corners: first_corner..drawing.corners.len(),
            });
        }
        drawing
    }
}

impl Drawing {
    /// The shapes of a layer that show at a zoom, which come first in it.
    pub fn visible_shapes(&self, layer: &Layer, pixels_per_millimetre: f32) -> Range<usize> {
        let shapes = self.shapes.get(layer.shapes.clone()).unwrap_or_default();
        let count = shapes.partition_point(|shape| shape.shown_from <= pixels_per_millimetre);
        layer.shapes.start..layer.shapes.start + count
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
