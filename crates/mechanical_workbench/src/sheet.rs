//! A sheet of a 2D drawing as the engine lays it out, to be painted and clicked.
//! Lengths are in millimetres on paper, from the top left corner.

use std::collections::HashMap;

use engineering_workbench::Extent;
use gpui::SharedString;
use serde::Deserialize;

use crate::drawing::Position;

/// The digits of the ids, which are numbers in base 32.
const ID_DIGITS: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const ID_LENGTH: u32 = 13;
/// The most that one quadratic curve turns when it stands for an arc.
const LARGEST_TURN: f32 = std::f32::consts::FRAC_PI_8;
/// Into how many lines a curve is split to measure how near a point is.
const CURVE_STEPS: u8 = 8;

pub type Place = [f32; 2];

/// The reply to SolidCraft's `drawing.scene` command.
#[derive(Deserialize)]
pub struct SheetReply {
    scene: Scene,
    objects: Vec<ObjectReply>,
}

#[derive(Deserialize)]
struct Scene {
    size_mm: Place,
    #[serde(default)]
    fonts: Vec<Font>,
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct ObjectReply {
    object: SharedString,
    kind: SharedString,
    boundary_mm: Option<Corners>,
    bounds_mm: Option<Corners>,
}

#[derive(Clone, Copy, Deserialize)]
struct Corners {
    min: Place,
    max: Place,
}

#[derive(Deserialize)]
struct Font {
    id: Vec<u8>,
    #[serde(default)]
    glyphs: HashMap<u32, Glyph>,
}

#[derive(Deserialize)]
struct Glyph {
    #[serde(default)]
    outline: Vec<Contour>,
}

#[derive(Deserialize)]
struct Contour {
    segs: Vec<Segment>,
}

#[derive(Deserialize)]
struct Group {
    object: u64,
    items: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Item {
    Stroke {
        path: Vec<Segment>,
        width_mm: f32,
    },
    Fill {
        region: Region,
    },
    Text {
        font: Vec<u8>,
        glyphs: Vec<PlacedGlyph>,
        origin: Place,
        scale: f32,
        angle: f32,
        #[serde(default)]
        slant: f32,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Region {
    outer: Contour,
    #[serde(default)]
    holes: Vec<Contour>,
}

#[derive(Deserialize)]
struct PlacedGlyph {
    id: u32,
    x: f32,
    #[serde(default)]
    rise: f32,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Segment {
    Line {
        a: Place,
        b: Place,
    },
    Conic {
        a: Place,
        apex: Place,
        b: Place,
    },
    Arc {
        center: Place,
        radius: f32,
        start: f32,
        sweep: f32,
    },
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Curve {
    pub start: Place,
    /// A line has none.
    pub control: Option<Place>,
    pub end: Place,
}

/// What the lines of a view look like to a person who measures them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Form {
    /// Goes along this direction, which has a length of one.
    Straight(Place),
    Round,
    Other,
}

#[derive(Debug)]
pub enum Ink {
    Line { width: f32, form: Form },
    Fill,
}

#[derive(Debug)]
pub struct Shape {
    pub object: SharedString,
    pub curves: Vec<Curve>,
    pub ink: Ink,
}

#[derive(Debug)]
pub struct Object {
    pub id: SharedString,
    pub kind: SharedString,
    pub extent: Extent,
}

#[derive(Debug, Default)]
pub struct Sheet {
    pub size: Place,
    pub objects: Vec<Object>,
    /// In the order in which they are painted.
    pub shapes: Vec<Shape>,
}

fn id_text(id: u64) -> SharedString {
    let digits = (0..ID_LENGTH).rev().map(|place| {
        let digit = (id >> (5 * place)) & 31;
        char::from(ID_DIGITS[digit as usize])
    });
    SharedString::new(digits.collect::<String>())
}

impl Segment {
    fn curves(&self) -> Vec<Curve> {
        match *self {
            Segment::Line { a, b } => vec![Curve {
                start: a,
                control: None,
                end: b,
            }],
            Segment::Conic { a, apex, b } => vec![Curve {
                start: a,
                control: Some(apex),
                end: b,
            }],
            Segment::Arc {
                center: [x, y],
                radius,
                start,
                sweep,
            } => {
                let count = (sweep.abs() / LARGEST_TURN).ceil().max(1.);
                let turn = sweep / count;
                let at = |angle: f32, radius: f32| {
                    let (sine, cosine) = angle.sin_cos();
                    [x + radius * cosine, y + radius * sine]
                };
                (0..count as usize)
                    .map(|index| {
                        let from = start + turn * index as f32;
                        Curve {
                            start: at(from, radius),
                            control: Some(at(from + turn / 2., radius / (turn / 2.).cos())),
                            end: at(from + turn, radius),
                        }
                    })
                    .collect()
            }
            Segment::Other => Vec::new(),
        }
    }
}

impl Curve {
    fn mapped(self, map: impl Fn(Place) -> Place) -> Self {
        Self {
            start: map(self.start),
            control: self.control.map(&map),
            end: map(self.end),
        }
    }

    fn at(&self, share: f32) -> Place {
        let mix = |from: Place, to: Place| {
            [
                from[0] + (to[0] - from[0]) * share,
                from[1] + (to[1] - from[1]) * share,
            ]
        };
        match self.control {
            Some(control) => mix(mix(self.start, control), mix(control, self.end)),
            None => mix(self.start, self.end),
        }
    }

    fn distance(&self, point: Place) -> f32 {
        let steps = self.control.map_or(1, |_| CURVE_STEPS);
        let share = |step: u8| f32::from(step) / f32::from(steps);
        (0..steps)
            .map(|step| line_distance(point, self.at(share(step)), self.at(share(step + 1))))
            .fold(f32::INFINITY, f32::min)
    }
}

fn line_distance(point: Place, start: Place, end: Place) -> f32 {
    let along = [end[0] - start[0], end[1] - start[1]];
    let to_point = [point[0] - start[0], point[1] - start[1]];
    let length = along[0] * along[0] + along[1] * along[1];
    let share = if length > 0. {
        ((to_point[0] * along[0] + to_point[1] * along[1]) / length).clamp(0., 1.)
    } else {
        0.
    };
    (to_point[0] - along[0] * share).hypot(to_point[1] - along[1] * share)
}

fn form_of(path: &[Segment]) -> Form {
    match path {
        // Paper has its Y axis up, and the canvas down.
        [Segment::Line { a, b }] => {
            let along = [b[0] - a[0], a[1] - b[1]];
            let length = along[0].hypot(along[1]);
            if length > 0. {
                Form::Straight(along.map(|side| side / length))
            } else {
                Form::Other
            }
        }
        [Segment::Arc { .. }, ..] => Form::Round,
        _ => Form::Other,
    }
}

impl Sheet {
    pub fn new(reply: SheetReply) -> Self {
        let SheetReply { scene, objects } = reply;
        let height = scene.size_mm[1];
        let turned = |[x, y]: Place| [x, height - y];
        let fonts: HashMap<_, _> = scene
            .fonts
            .iter()
            .map(|font| (font.id.as_slice(), &font.glyphs))
            .collect();
        let mut shapes = Vec::new();
        for group in scene.groups {
            let object = id_text(group.object);
            for item in group.items {
                let (curves, ink): (Vec<_>, _) = match item {
                    Item::Stroke { path, width_mm } => (
                        path.iter().flat_map(Segment::curves).collect(),
                        Ink::Line {
                            width: width_mm,
                            form: form_of(&path),
                        },
                    ),
                    Item::Fill { region } => {
                        let contours = [region.outer].into_iter().chain(region.holes);
                        let segments = contours.flat_map(|contour| contour.segs);
                        let curves = segments.flat_map(|segment| segment.curves());
                        (curves.collect(), Ink::Fill)
                    }
                    Item::Text {
                        font,
                        glyphs,
                        origin,
                        scale,
                        angle,
                        slant,
                    } => {
                        let Some(font) = fonts.get(font.as_slice()) else {
                            continue;
                        };
                        let (sine, cosine) = angle.sin_cos();
                        let mut curves = Vec::new();
                        for placed in glyphs {
                            let Some(glyph) = font.get(&placed.id) else {
                                continue;
                            };
                            let place = |[x, y]: Place| {
                                let across = placed.x + (x + slant * y) * scale;
                                let up = placed.rise + y * scale;
                                [
                                    origin[0] + across * cosine - up * sine,
                                    origin[1] + across * sine + up * cosine,
                                ]
                            };
                            let segments = glyph.outline.iter().flat_map(|contour| &contour.segs);
                            let outline = segments.flat_map(Segment::curves);
                            curves.extend(outline.map(|curve| curve.mapped(place)));
                        }
                        (curves, Ink::Fill)
                    }
                    Item::Other => continue,
                };
                shapes.push(Shape {
                    object: object.clone(),
                    curves: curves
                        .into_iter()
                        .map(|curve| curve.mapped(turned))
                        .collect(),
                    ink,
                });
            }
        }
        let objects = objects.into_iter().filter_map(|object| {
            let bounds = object.boundary_mm.or(object.bounds_mm)?;
            Some(Object {
                id: object.object,
                kind: object.kind,
                extent: Extent::of([turned(bounds.min), turned(bounds.max)]),
            })
        });
        Self {
            size: scene.size_mm,
            objects: objects.collect(),
            shapes,
        }
    }

    /// Where a point is for the engine, which measures up from the lower left
    /// corner.
    pub fn on_paper(&self, [x, y]: Place) -> Position {
        [f64::from(x), f64::from(self.size[1] - y)]
    }

    pub fn object(&self, id: &str) -> Option<&Object> {
        self.objects.iter().find(|object| object.id == id)
    }

    /// The smallest thing around a point, except the sheet itself.
    pub fn object_at(&self, point: Place, band: f32) -> Option<&Object> {
        self.smallest_at(point, band, |object| object.kind != "drawing_border")
    }

    pub fn view_at(&self, point: Place) -> Option<&Object> {
        self.smallest_at(point, 0., |object| object.kind == "view")
    }

    fn smallest_at(
        &self,
        [x, y]: Place,
        band: f32,
        is_meant: impl Fn(&Object) -> bool,
    ) -> Option<&Object> {
        let area = |object: &Object| {
            let [width, height] = object.extent.size();
            width * height
        };
        let around = self.objects.iter().filter(|object| {
            let Extent { min, max } = object.extent;
            is_meant(object)
                && (min[0] - band..=max[0] + band).contains(&x)
                && (min[1] - band..=max[1] + band).contains(&y)
        });
        around.min_by(|one, other| area(one).total_cmp(&area(other)))
    }

    /// What the line of a view that is nearest to a point looks like.
    pub fn form_at(&self, view: &str, point: Place) -> Form {
        let mut nearest = (f32::INFINITY, Form::Other);
        for shape in self.shapes.iter().filter(|shape| shape.object == view) {
            let Ink::Line { form, .. } = shape.ink else {
                continue;
            };
            let distances = shape.curves.iter().map(|curve| curve.distance(point));
            let distance = distances.fold(f32::INFINITY, f32::min);
            if distance < nearest.0 {
                nearest = (distance, form);
            }
        }
        nearest.1
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sheet() -> Sheet {
        let line = |a: Place, b: Place| {
            json!({
                "kind": "stroke", "closed": false, "width_mm": 0.5,
                "path": [{ "type": "line", "a": a, "b": b }],
            })
        };
        let circle = json!({
            "kind": "stroke", "closed": true, "width_mm": 0.5,
            "path": [{
                "type": "arc", "center": [50, 50], "radius": 10, "start": 0,
                "sweep": std::f32::consts::TAU,
            }],
        });
        let text = json!({
            "kind": "text", "font": [7], "origin": [100, 20], "scale": 0.01,
            "angle": std::f32::consts::FRAC_PI_2, "slant": 0,
            "glyphs": [{ "id": 3, "x": 2, "rise": 0, "advance": 1 }],
        });
        let bounds = json!({ "min": [30, 30], "max": [70, 70] });
        let reply = json!({
            "scene": {
                "size_mm": [200, 100],
                "fonts": [{ "id": [7], "glyphs": { "3": { "outline": [{ "segs": [
                    { "type": "line", "a": [0, 0], "b": [100, 0] },
                    { "type": "conic", "a": [100, 0], "apex": [100, 100], "b": [0, 0], "w": 1 },
                ] }] } } }],
                "groups": [
                    { "object": 1, "kind": "view", "items": [
                        line([30., 30.], [70., 30.]), circle, { "kind": "picture", "rect": 1 },
                    ] },
                    { "object": 33, "kind": "note", "items": [text] },
                ],
            },
            "objects": [
                { "object": "0000000000001", "kind": "view", "boundary_mm": bounds },
                { "object": "0000000000011", "kind": "note",
                  "bounds_mm": { "min": [60, 60], "max": [65, 65] } },
                { "object": "z", "kind": "drawing_border",
                  "bounds_mm": { "min": [60, 60], "max": [61, 61] } },
            ],
        });
        Sheet::new(serde_json::from_value(reply).unwrap())
    }

    #[test]
    fn test_ids_are_numbers_in_base_32() {
        assert_eq!(id_text(33), "0000000000011");
        assert_eq!(id_text(u64::MAX), "fzzzzzzzzzzzz");
    }

    #[test]
    fn test_shapes_belong_to_objects_and_stand_upright() {
        let sheet = sheet();
        assert_eq!(sheet.shapes.len(), 3);
        for shape in &sheet.shapes {
            assert!(sheet.object(&shape.object).is_some());
        }
        assert_eq!(sheet.shapes[0].curves[0].start, [30., 70.]);
        assert_eq!(sheet.on_paper([30., 70.]), [30., 30.]);
        // Text that is turned to the left runs up the sheet.
        let letter = &sheet.shapes[2].curves[0];
        let is_near = |point: Place, x: f32, y: f32| (point[0] - x).hypot(point[1] - y) < 1e-3;
        assert!(is_near(letter.start, 100., 78.), "{letter:?}");
        assert!(is_near(letter.end, 100., 77.), "{letter:?}");
    }

    #[test]
    fn test_arcs_stay_round() {
        let sheet = sheet();
        for curve in &sheet.shapes[1].curves {
            for share in [0., 0.25, 0.5, 1.] {
                let [x, y] = curve.at(share);
                let radius = (x - 50.).hypot(y - 50.);
                assert!((radius - 10.).abs() < 0.01, "{radius}");
            }
        }
    }

    #[test]
    fn test_finds_what_is_under_a_point() {
        let sheet = sheet();
        let id = |object: Option<&Object>| object.map(|object| object.id.to_string());
        let note = Some("0000000000011".to_owned());
        assert_eq!(id(sheet.object_at([61., 39.], 0.)), note);
        assert_eq!(id(sheet.object_at([59., 41.], 2.)), note);
        let view = Some("0000000000001".to_owned());
        assert_eq!(id(sheet.object_at([40., 50.], 0.)), view);
        assert_eq!(id(sheet.view_at([61., 39.])), view);
        assert_eq!(id(sheet.object_at([5., 5.], 0.)), None);
        assert_eq!(
            sheet.form_at("0000000000001", [40., 69.]),
            Form::Straight([1., 0.])
        );
        assert_eq!(sheet.form_at("0000000000001", [50., 41.]), Form::Round);
    }
}
