//! What a click on the canvas picks: faces, edges, corners and bodies of the
//! part, and the curves and points of its sketches.

use std::collections::{HashMap, HashSet};

use engineering_workbench::camera::{
    Plane, Ray, Segment, Vector, Vertex, add, cross, dot, normalized, scaled, subtract,
};
use gpui::SharedString;

use crate::{
    drawing::{Position, distance, rounded},
    layout::{Input, Source, Target},
    part::{Part, Sketch, point_on, segments_along},
    pictures::cross_around,
    snapping::Snap,
};

/// The engine finds an edge by a point near it, so points of neighbouring
/// faces that are this close, in millimetres, are the same.
const SAME_POINT: f32 = 1e-3;

/// The lines at the end of an outline that mark the place of a pick.
const CROSS_LINES: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pickable {
    Face,
    Edge,
    Corner,
    Body,
    Curve,
    /// A curve of a sketch that is not the open one.
    OtherCurve,
    SketchPoint,
    Region,
    Plane,
    Spot,
    /// A point of a 3D scan.
    Scanned,
}

impl Input {
    /// What a click can give to this input. The first that fits wins.
    pub fn accepts(&self) -> &'static [Pickable] {
        use Pickable::*;
        match self {
            Input::Pick(target) | Input::PickMany(target) | Input::PickSome(target, _) => {
                match target {
                    Target::Face
                    | Target::FaceOfBody
                    | Target::NumberedFace
                    | Target::Inside
                    | Target::PlaceOnFace => &[Face],
                    Target::Edge | Target::EdgesOfBody => &[Edge],
                    Target::Vertex => &[Corner],
                    Target::Body => &[Body],
                    Target::Geometry => &[Corner, Edge, Face],
                    Target::Place | Target::PlaceOf("") => &[Edge, Face],
                    Target::PlaceOf(_) => &[Face],
                    Target::Crossing | Target::Seat => &[Edge, Face],
                    Target::Curve | Target::CurveAt | Target::CurveNear | Target::CurveOfSketch => {
                        &[Curve]
                    }
                    Target::OtherCurve => &[OtherCurve],
                    Target::Meeting => &[OtherCurve, Face],
                    Target::Spot => &[Spot],
                    Target::Scanned => &[Scanned],
                    Target::SketchPoint => &[SketchPoint],
                    Target::SketchEntity => &[SketchPoint, Curve],
                    Target::Region => &[Region],
                }
            }
            Input::Chain(..) | Input::Sections | Input::Name(Source::Sketches) => &[Curve],
            Input::Plane => &[Plane, Face],
            Input::Axis => &[Curve, Edge, Face],
            Input::Direction => &[Edge],
            _ => &[],
        }
    }

    /// Whether a click is drawn to exact places on the face.
    pub fn snaps(&self) -> bool {
        matches!(self, Input::Pick(Target::PlaceOnFace | Target::Seat))
    }

    /// Whether a pick has to say on which component it is.
    pub fn is_place(&self) -> bool {
        matches!(self, Input::Pick(Target::Place | Target::PlaceOf(_)))
    }

    pub fn takes_many(&self) -> bool {
        matches!(
            self,
            Input::PickMany(_)
                | Input::PickSome(..)
                | Input::Chain(..)
                | Input::Sections
                | Input::Names(_)
        )
    }

    /// The parameter that takes the place where a curve was clicked.
    pub fn place_name(&self) -> Option<&'static str> {
        match self {
            Input::Pick(Target::CurveAt) => Some("at"),
            Input::Pick(Target::CurveNear) => Some("near"),
            _ => None,
        }
    }

    /// How many clicks complete the input, unless a person says when.
    pub fn wanted(&self) -> Option<usize> {
        match self {
            Input::PickSome(_, count) => Some(*count),
            _ => (!self.takes_many()).then_some(1),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pick {
    pub item: PickedItem,
    /// Shows on the canvas what was picked.
    pub outline: Vec<Segment>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PickedItem {
    Face {
        index: usize,
        point: Vector,
        /// Out of the body, at the point.
        normal: Vector,
        is_flat: bool,
        body: SharedString,
        /// Its number among the faces of the body.
        number: usize,
        /// What the exact place is that the click was drawn to.
        snap: Option<&'static str>,
    },
    Edge {
        point: Vector,
        direction: Vector,
        body: SharedString,
    },
    Corner(Vector),
    Body(SharedString),
    /// A place on a component, for a joint.
    Place {
        occurrence: SharedString,
        kind: &'static str,
        point: Vector,
    },
    Curve {
        sketch: u64,
        sketch_name: SharedString,
        id: SharedString,
        at: Position,
    },
    SketchPoint(SharedString),
    Region(Position),
    Plane(SharedString),
    Spot(Position),
    Scanned(Vector),
}

impl Pick {
    pub fn spot(plane: Plane, at: Position, size: f64) -> Self {
        Self {
            item: PickedItem::Spot(at),
            outline: cross_at(plane, at, size),
        }
    }

    /// Moves a pick on a face, and the cross that marks it.
    pub fn move_by(&mut self, way: Vector) {
        if let PickedItem::Face { point, snap, .. } = &mut self.item {
            *point = add(*point, way);
            *snap = None;
            for line in self.outline.iter_mut().rev().take(CROSS_LINES) {
                line.start = add(line.start, way);
                line.end = add(line.end, way);
            }
        }
    }

    /// Moves a pick on a face to an exact place on it, and marks the place.
    pub fn snapped_to(mut self, exact: Option<Snap>, plane: Option<Plane>, size: f64) -> Self {
        if let PickedItem::Face { point, snap, .. } = &mut self.item {
            if let Some(exact) = exact {
                *point = exact.point;
                *snap = Some(exact.title);
            }
            if let Some(plane) = plane {
                let at = plane.position_of(*point).map(f64::from);
                self.outline.extend(cross_at(plane, at, size));
            }
        }
        self
    }

    pub fn is_same(&self, other: &Self) -> bool {
        match (&self.item, &other.item) {
            (PickedItem::Face { index, .. }, PickedItem::Face { index: other, .. }) => {
                index == other
            }
            (PickedItem::Edge { .. }, PickedItem::Edge { .. }) => self.outline == other.outline,
            (
                PickedItem::Curve { sketch, id, .. },
                PickedItem::Curve {
                    sketch: other_sketch,
                    id: other,
                    ..
                },
            ) => sketch == other_sketch && id == other,
            (item, other) => item == other,
        }
    }

    pub fn is_accepted_by(&self, accepted: &[Pickable]) -> bool {
        let kind = match &self.item {
            PickedItem::Face { .. } => Pickable::Face,
            PickedItem::Edge { .. } => Pickable::Edge,
            PickedItem::Corner(_) => Pickable::Corner,
            PickedItem::Body(_) => Pickable::Body,
            PickedItem::Curve { .. } => Pickable::Curve,
            PickedItem::SketchPoint(_) => Pickable::SketchPoint,
            PickedItem::Region(_) => Pickable::Region,
            PickedItem::Plane(_) => Pickable::Plane,
            PickedItem::Spot(_) => Pickable::Spot,
            PickedItem::Scanned(_) => Pickable::Scanned,
            PickedItem::Place { .. } => return false,
        };
        accepted.contains(&kind)
    }

    pub fn is_straight(&self) -> bool {
        let mut directions = self
            .outline
            .iter()
            .map(|segment| normalized(subtract(segment.end, segment.start)));
        let Some(first) = directions.next() else {
            return true;
        };
        directions.all(|direction| dot(first, direction).abs() > 0.9999)
    }

    /// What it is, for a list with one or several picks.
    pub fn title(&self) -> SharedString {
        match &self.item {
            PickedItem::Face { snap, .. } => snap.unwrap_or("Face").into(),
            PickedItem::Edge { .. } => "Edge".into(),
            PickedItem::Corner(_) => "Corner".into(),
            PickedItem::Body(name) | PickedItem::Plane(name) => name.clone(),
            PickedItem::Place { occurrence, .. } => occurrence.clone(),
            PickedItem::Curve { id, .. } | PickedItem::SketchPoint(id) => id.clone(),
            PickedItem::Region(_) => "Area".into(),
            PickedItem::Scanned([x, y, z]) => format!("{x:.1}, {y:.1}, {z:.1}").into(),
            PickedItem::Spot([x, y]) => format!("{x}, {y}").into(),
        }
    }
}

pub type Key = [i64; 3];

fn key(point: Vector) -> Key {
    point.map(|side| (side / SAME_POINT).round() as i64)
}

/// The same for the edges of two faces that meet.
pub fn ends(segment: &Segment) -> [Key; 2] {
    let mut ends = [key(segment.start), key(segment.end)];
    ends.sort_unstable();
    ends
}

/// How far a segment passes from a line of sight, and where along it.
fn approach(ray: Ray, segment: &Segment) -> (f32, Vector) {
    let across = |vector: Vector| {
        let depth = dot(vector, ray.direction);
        subtract(vector, scaled(ray.direction, depth))
    };
    let start = across(subtract(segment.start, ray.origin));
    let along = subtract(segment.end, segment.start);
    let flat = across(along);
    let length = dot(flat, flat);
    let share = if length > 0. {
        (-dot(start, flat) / length).clamp(0., 1.)
    } else {
        0.
    };
    let nearest = add(start, scaled(flat, share));
    (
        dot(nearest, nearest).sqrt(),
        add(segment.start, scaled(along, share)),
    )
}

fn cross_at(plane: Plane, [x, y]: Position, size: f64) -> Vec<Segment> {
    let mut lines = segments_along(plane, &[[x - size, y - size], [x + size, y + size]]);
    lines.extend(segments_along(
        plane,
        &[[x - size, y + size], [x + size, y - size]],
    ));
    lines
}

fn pick_curve(sketches: Vec<&Sketch>, ray: Ray, reach: f32) -> Option<Pick> {
    let mut nearest: Option<(f32, Pick)> = None;
    for sketch in sketches {
        for curve in &sketch.curves {
            let outline = segments_along(sketch.plane, &curve.points);
            for segment in &outline {
                let (distance, point) = approach(ray, segment);
                if distance > reach || nearest.as_ref().is_some_and(|(best, _)| *best <= distance) {
                    continue;
                }
                let at = sketch.plane.position_of(point);
                let item = PickedItem::Curve {
                    sketch: sketch.id,
                    sketch_name: sketch.name.clone(),
                    id: curve.id.clone(),
                    at: at.map(|side| rounded(side.into())),
                };
                let outline = outline.clone();
                nearest = Some((distance, Pick { item, outline }));
            }
        }
    }
    nearest.map(|(_, pick)| pick)
}

/// The outline of a plane that has no end, around its middle.
pub fn plane_outline(plane: Plane, half: f64) -> Vec<Segment> {
    let corners = [
        [-half, -half],
        [half, -half],
        [half, half],
        [-half, half],
        [-half, -half],
    ];
    segments_along(plane, &corners)
}

impl Part {
    /// The nearest thing on a line of sight that is accepted. `reach` is how
    /// far it can be from the line, in millimetres.
    pub fn pick(&self, ray: Ray, reach: f32, accepted: &[Pickable]) -> Option<Pick> {
        accepted.iter().find_map(|kind| match kind {
            Pickable::Face => self.pick_face(ray),
            Pickable::Body => self.pick_body(ray),
            Pickable::Edge => self.pick_edge(ray, reach),
            Pickable::Corner => self.pick_corner(ray, reach),
            Pickable::Curve => pick_curve(self.shown_sketches(), ray, reach),
            Pickable::OtherCurve => {
                let open = self.active_sketch.as_ref().map(|sketch| sketch.id);
                let others = self.sketches.iter();
                let others = others.filter(|sketch| Some(sketch.id) != open);
                pick_curve(others.collect(), ray, reach)
            }
            Pickable::SketchPoint => self.pick_sketch_point(ray, reach),
            Pickable::Region => self.pick_region(ray, reach),
            Pickable::Plane => self.pick_plane(ray),
            // The canvas makes it, because its grid depends on the zoom.
            Pickable::Spot => None,
            Pickable::Scanned => self.pick_scanned(ray, reach),
        })
    }

    /// The nearest point to the person among those close to a line of sight.
    fn pick_scanned(&self, ray: Ray, reach: f32) -> Option<Pick> {
        let mut nearest: Option<(f32, Vector)> = None;
        for cloud in self.clouds.iter().filter(|cloud| cloud.is_visible) {
            for scanned in cloud.points.iter().flat_map(|points| &points.points) {
                let point = cloud.placement.point(scanned.position);
                let offset = subtract(point, ray.origin);
                let depth = dot(offset, ray.direction);
                let aside = subtract(offset, scaled(ray.direction, depth));
                let is_near = dot(aside, aside) <= reach * reach;
                if is_near && nearest.is_none_or(|(best, _)| depth < best) {
                    nearest = Some((depth, point));
                }
            }
        }
        let (_, point) = nearest?;
        Some(Pick {
            item: PickedItem::Scanned(point),
            outline: cross_around(point, reach),
        })
    }

    /// Half of the side with which planes are drawn.
    pub fn plane_size(&self) -> f64 {
        let size = self.extent().map_or(0., |extent| {
            subtract(extent.max, extent.min)
                .into_iter()
                .fold(0., f32::max)
        });
        f64::from(size * 0.6).max(15.)
    }

    fn outline_of(&self, face: usize) -> Vec<Segment> {
        let edges = self.faces.get(face).map(|face| face.edges.clone());
        edges
            .and_then(|edges| self.edges.get(edges))
            .unwrap_or_default()
            .to_vec()
    }

    pub fn is_flat(&self, face: usize) -> bool {
        let corners = self.faces.get(face).map(|face| face.indices.clone());
        let corners = corners.and_then(|corners| self.indices.get(corners));
        let mut normals = corners
            .unwrap_or_default()
            .iter()
            .filter_map(|corner| self.vertices.get(*corner as usize))
            .map(|vertex| vertex.normal);
        let Some(first) = normals.next() else {
            return true;
        };
        normals.all(|normal| dot(first, normal) > 0.9999)
    }

    fn pick_face(&self, ray: Ray) -> Option<Pick> {
        let (index, point) = self.face_at(ray)?;
        let body = self.faces.get(index)?.body;
        let corners = self.indices.get(self.faces.get(index)?.indices.clone())?;
        let corners = corners
            .iter()
            .filter_map(|corner| self.vertices.get(*corner as usize));
        let away = |corner: &Vertex| {
            let offset = subtract(corner.position, point);
            dot(offset, offset)
        };
        let nearest = corners.min_by(|one, other| away(one).total_cmp(&away(other)))?;
        let before = self.faces.iter().take(index);
        Some(Pick {
            item: PickedItem::Face {
                body: self.bodies.get(body)?.name.clone(),
                number: before.filter(|face| face.body == body).count(),
                index,
                point,
                normal: normalized(nearest.normal),
                is_flat: self.is_flat(index),
                snap: None,
            },
            outline: self.outline_of(index),
        })
    }

    fn pick_body(&self, ray: Ray) -> Option<Pick> {
        let (index, _) = self.face_at(ray)?;
        self.body_pick(self.faces.get(index)?.body)
    }

    /// The body that a face or an edge belongs to.
    pub fn body_of(&self, pick: &Pick) -> Option<usize> {
        match &pick.item {
            PickedItem::Face { index, .. } => Some(self.faces.get(*index)?.body),
            PickedItem::Edge { .. } => {
                let first = pick.outline.first()?;
                let edge = self.edges.iter().position(|edge| edge == first)?;
                let face = self.faces.iter().find(|face| face.edges.contains(&edge))?;
                Some(face.body)
            }
            PickedItem::Body(name) => self.bodies.iter().position(|body| body.name == *name),
            _ => None,
        }
    }

    /// The plane of a flat face, seen from outside the part.
    pub fn plane_of(&self, face: usize, origin: Vector) -> Option<Plane> {
        let corner = *self.indices.get(self.faces.get(face)?.indices.start)?;
        let normal = normalized(self.vertices.get(corner as usize)?.normal);
        // Up stays up, but a face that looks up or down has no such side.
        let across = if normal[2].abs() > 0.999 {
            [1., 0., 0.]
        } else {
            cross([0., 0., 1.], normal)
        };
        let across = subtract(across, scaled(normal, dot(across, normal)));
        let x_dir = normalized(across);
        Some(Plane {
            origin,
            x_dir,
            y_dir: cross(normal, x_dir),
        })
    }

    pub fn body_pick(&self, body: usize) -> Option<Pick> {
        let faces = (0..self.faces.len()).filter(|face| self.faces[*face].body == body);
        Some(Pick {
            item: PickedItem::Body(self.bodies.get(body)?.name.clone()),
            outline: faces.flat_map(|face| self.outline_of(face)).collect(),
        })
    }

    /// How deep a line of sight reaches before a face stops it.
    pub fn sight(&self, ray: Ray, reach: f32) -> f32 {
        self.surface_at(ray).map_or(f32::INFINITY, |(_, point)| {
            // An edge can lie a little behind the face next to it.
            dot(subtract(point, ray.origin), ray.direction) + 4. * reach
        })
    }

    fn nearest_edge(&self, ray: Ray, reach: f32) -> Option<(usize, Vector)> {
        let sight = self.sight(ray, reach);
        let faces = self.faces.iter();
        let beads = faces.filter(|face| self.is_bead(face.body));
        let beads: Vec<_> = beads.map(|face| face.edges.clone()).collect();
        self.edges
            .iter()
            .enumerate()
            .filter(|(index, _)| !beads.iter().any(|edges| edges.contains(index)))
            .filter_map(|(index, segment)| {
                let (distance, point) = approach(ray, segment);
                let depth = dot(subtract(point, ray.origin), ray.direction);
                (distance <= reach && depth <= sight).then_some((index, distance, point))
            })
            .min_by(|(_, one, _), (_, other, _)| one.total_cmp(other))
            .map(|(index, _, point)| (index, point))
    }

    fn pick_edge(&self, ray: Ray, reach: f32) -> Option<Pick> {
        let (nearest, _) = self.nearest_edge(ray, reach)?;
        let segment = self.edges.get(nearest)?;
        let face_of = |index: usize| {
            self.faces
                .iter()
                .position(|face| face.edges.contains(&index))
        };
        let face = face_of(nearest)?;
        let body = self.bodies.get(self.faces.get(face)?.body)?.name.clone();
        // An edge is where the same two faces meet.
        let mut faces_at: HashMap<[Key; 2], Vec<usize>> = HashMap::new();
        for (index, face) in self.faces.iter().enumerate() {
            for segment in self.edges.get(face.edges.clone()).unwrap_or_default() {
                faces_at.entry(ends(segment)).or_default().push(index);
            }
        }
        let neighbours = faces_at.get(&ends(segment))?.clone();
        let mut rest: Vec<_> = self
            .outline_of(face)
            .into_iter()
            .filter(|segment| faces_at.get(&ends(segment)) == Some(&neighbours))
            .collect();
        let mut reached = HashSet::from(ends(segment));
        let mut outline = Vec::new();
        loop {
            let (joined, others): (Vec<_>, Vec<_>) = rest
                .into_iter()
                .partition(|segment| ends(segment).iter().any(|end| reached.contains(end)));
            if joined.is_empty() {
                break;
            }
            reached.extend(joined.iter().flat_map(ends));
            outline.extend(joined);
            rest = others;
        }
        Some(Pick {
            item: PickedItem::Edge {
                // The middle, because several edges can meet at its ends.
                point: scaled(add(segment.start, segment.end), 0.5),
                direction: normalized(subtract(segment.end, segment.start)),
                body,
            },
            outline,
        })
    }

    fn pick_corner(&self, ray: Ray, reach: f32) -> Option<Pick> {
        let sight = self.sight(ray, reach);
        let mut faces_at: HashMap<Key, (Vector, HashSet<usize>)> = HashMap::new();
        for (index, face) in self.faces.iter().enumerate() {
            for segment in self.edges.get(face.edges.clone()).unwrap_or_default() {
                for end in [segment.start, segment.end] {
                    let entry = faces_at.entry(key(end));
                    entry.or_insert((end, HashSet::new())).1.insert(index);
                }
            }
        }
        let (point, _) = faces_at
            .into_values()
            .filter(|(_, faces)| faces.len() > 2)
            .filter_map(|(point, _)| {
                let end = Segment {
                    start: point,
                    end: point,
                };
                let (distance, _) = approach(ray, &end);
                let depth = dot(subtract(point, ray.origin), ray.direction);
                (distance <= reach && depth <= sight).then_some((point, distance))
            })
            .min_by(|(_, one), (_, other)| one.total_cmp(other))?;
        let arms = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
        Some(Pick {
            item: PickedItem::Corner(point),
            outline: arms
                .map(|arm| Segment {
                    start: subtract(point, scaled(arm, reach)),
                    end: add(point, scaled(arm, reach)),
                })
                .to_vec(),
        })
    }

    fn shown_sketches(&self) -> Vec<&Sketch> {
        match &self.active_sketch {
            Some(sketch) => vec![sketch],
            None => self.sketches.iter().collect(),
        }
    }

    fn pick_sketch_point(&self, ray: Ray, reach: f32) -> Option<Pick> {
        let sketch = self.active_sketch.as_ref()?;
        let at = sketch.plane.crossed_by(ray)?.map(f64::from);
        let (point, reach) = (sketch.point_near(at, reach.into())?, f64::from(reach));
        Some(Pick {
            item: PickedItem::SketchPoint(point.id.clone()),
            outline: cross_at(sketch.plane, point.at, reach * 0.7),
        })
    }

    fn pick_region(&self, ray: Ray, reach: f32) -> Option<Pick> {
        let sketch = self.active_sketch.as_ref().or(self.sketches.last())?;
        let at = sketch.plane.crossed_by(ray)?;
        let at = at.map(|side| rounded(side.into()));
        Some(Pick {
            item: PickedItem::Region(at),
            outline: cross_at(sketch.plane, at, reach.into()),
        })
    }

    fn pick_plane(&self, ray: Ray) -> Option<Pick> {
        let size = self.plane_size();
        let sight = self.sight(ray, 0.);
        self.planes
            .iter()
            .filter_map(|named| {
                let at = named.plane.crossed_by(ray)?.map(f64::from);
                let point = point_on(named.plane, at);
                let depth = dot(subtract(point, ray.origin), ray.direction);
                let is_inside = at.iter().all(|side| side.abs() <= size);
                (is_inside && depth <= sight).then_some((named, depth))
            })
            .min_by(|(_, one), (_, other)| one.total_cmp(other))
            .map(|(named, _)| Pick {
                item: PickedItem::Plane(named.name.clone()),
                outline: plane_outline(named.plane, size),
            })
    }
}

impl Sketch {
    pub fn point_near(&self, at: Position, reach: f64) -> Option<&crate::part::SketchPoint> {
        self.points
            .iter()
            .map(|point| (point, distance(point.at, at)))
            .filter(|(_, distance)| *distance <= reach)
            .min_by(|(_, one), (_, other)| one.total_cmp(other))
            .map(|(point, _)| point)
    }
}
