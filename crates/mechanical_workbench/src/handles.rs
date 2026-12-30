//! The arrows on the canvas that set a size when a person drags them: of the
//! open tool, and of the section.

use engineering_workbench::{
    camera::{
        Camera, Plane, Segment, Vector, Vertex, add, cross, dot, normalized, scaled, subtract,
    },
    grid_step,
};
use gpui::{Pixels, Point, Size, px};
use ui::prelude::*;

use crate::{
    PartCanvas,
    drawing::rounded,
    freeform,
    layout::Along,
    part::{Part, Sketch, point_on},
    picking::{Pick, PickedItem},
};

/// In pixels, whatever the zoom.
const LENGTH: f32 = 46.;
const HEAD: f32 = 11.;
/// How near the pointer has to be to an arrow to take it, in pixels.
const REACH: f32 = 8.;
/// An arrow that points at the person or away is too short to drag.
const SHORTEST: f32 = 0.2;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Sized {
    Form,
    Section,
    /// Points of a cage, along an axis.
    Cage(usize),
}

#[derive(Clone, Copy, Debug)]
pub struct Handle {
    sized: Sized,
    /// Where the size begins.
    anchor: Vector,
    /// Where it grows to. Longer than one if the arrow is faster than the size.
    pub direction: Vector,
    value: f32,
    along: Option<Along>,
}

/// An arrow that a person is dragging.
pub struct Dragged {
    handle: Handle,
    start: Point<Pixels>,
}

impl Handle {
    pub fn tail(&self) -> Vector {
        add(self.anchor, scaled(self.direction, self.value))
    }

    pub fn tip(&self, camera: &Camera) -> Vector {
        let forward = normalized(self.direction);
        add(self.tail(), scaled(forward, LENGTH / camera.scale))
    }

    fn is_in_sight(&self, camera: &Camera) -> bool {
        let forward = normalized(self.direction);
        dot(forward, camera.right).hypot(dot(forward, camera.up)) > SHORTEST
    }

    pub fn arrow(&self, camera: &Camera) -> Vec<Segment> {
        let forward = normalized(self.direction);
        let across = normalized(cross(forward, camera.back()));
        let (start, end) = (self.tail(), self.tip(camera));
        let head = HEAD / camera.scale;
        let mut lines = vec![Segment { start, end }];
        for side in [-0.5, 0.5] {
            let barb = add(
                subtract(end, scaled(forward, head)),
                scaled(across, head * side),
            );
            lines.push(Segment { start: barb, end });
        }
        lines
    }

    /// How far a point of the canvas is from the arrow, in pixels.
    fn distance(&self, position: Point<Pixels>, camera: &Camera, canvas: Size<Pixels>) -> f32 {
        let flat = |point: Point<Pixels>| [point.x.as_f32(), point.y.as_f32()];
        let start = flat(camera.shown_at(self.tail(), canvas));
        let end = flat(camera.shown_at(self.tip(camera), canvas));
        let position = flat(position);
        let along = [end[0] - start[0], end[1] - start[1]];
        let from = [position[0] - start[0], position[1] - start[1]];
        let length = along[0] * along[0] + along[1] * along[1];
        let share = (from[0] * along[0] + from[1] * along[1]) / length.max(1e-6);
        // Where the arrows of a cage meet, a press takes the point itself.
        let first = if matches!(self.sized, Sized::Cage(_)) {
            0.3
        } else {
            0.
        };
        let share = share.clamp(first, 1.);
        (from[0] - share * along[0]).hypot(from[1] - share * along[1])
    }

    /// The size after the arrow has moved by so much on the screen.
    fn dragged(&self, moved: Point<Pixels>, camera: &Camera) -> f32 {
        let right = dot(self.direction, camera.right);
        let up = dot(self.direction, camera.up);
        let along = moved.x.as_f32() * right - moved.y.as_f32() * up;
        let change = along / ((right * right + up * up) * camera.scale);
        let step = grid_step(camera.scale * 2.);
        let value = ((self.value + change) / step).round() * step;
        let value = match self.along {
            // Nothing can have a size of zero, and some not less than that.
            Some(along) if along.is_positive() => value.max(step),
            Some(_) if value == 0. => step.copysign(self.value + change),
            _ => value,
        };
        rounded(value.into()) as f32
    }
}

impl Part {
    /// Points out of the part at a place on a face.
    fn normal_at(&self, face: usize, point: Vector) -> Option<Vector> {
        let corners = self.indices.get(self.faces.get(face)?.indices.clone())?;
        let vertices = corners
            .iter()
            .filter_map(|corner| self.vertices.get(*corner as usize));
        let far = |position: Vector| {
            let offset = subtract(position, point);
            dot(offset, offset)
        };
        let nearest = vertices.min_by(|one, other| {
            let (one, other) = (far(one.position), far(other.position));
            one.total_cmp(&other)
        })?;
        Some(normalized(nearest.normal))
    }

    /// Where the middle of a rounded edge would move: into the part, or out of
    /// it in an inner corner.
    fn round_from(&self, edge: &Segment) -> Option<Vector> {
        let is_end = |point: Vector| {
            [edge.start, edge.end].into_iter().any(|end| {
                let offset = subtract(point, end);
                dot(offset, offset) < 1e-6
            })
        };
        let (triangles, _) = self.indices.as_chunks::<3>();
        let sides: Vec<_> = triangles
            .iter()
            .filter_map(|triangle| {
                let corners = triangle.map(|corner| self.vertices.get(corner as usize));
                let [Some(one), Some(two), Some(three)] = corners else {
                    return None;
                };
                let (ends, others) = [one, two, three]
                    .into_iter()
                    .partition::<Vec<&Vertex>, _>(|vertex| is_end(vertex.position));
                match (ends.as_slice(), others.as_slice()) {
                    ([end, _], [other]) => Some((normalized(end.normal), other.position)),
                    _ => None,
                }
            })
            .collect();
        let [(first, inside), (second, _)] = sides.as_slice() else {
            return None;
        };
        let out = normalized(add(*first, *second));
        let is_outer = dot(subtract(*inside, edge.start), *second) < 0.;
        (dot(out, out) > 0.5).then(|| scaled(out, if is_outer { -1. } else { 1. }))
    }

    fn sketch_of(&self, pick: &Pick) -> Option<&Sketch> {
        let PickedItem::Curve { sketch, .. } = &pick.item else {
            return None;
        };
        self.sketches.iter().find(|shown| shown.id == *sketch)
    }

    /// Where a size of a tool begins on the part, and where it grows to.
    fn place_for(
        &self,
        along: Along,
        picks: &[Pick],
        sketch: Option<&str>,
        base: Option<&str>,
    ) -> Option<(Vector, Vector)> {
        let face = picks.iter().find_map(|pick| match pick.item {
            PickedItem::Face { index, point, .. } => Some((index, point)),
            _ => None,
        });
        match along {
            Along::Sketch => {
                let named = || self.sketches.iter().find(|it| sketch == Some(&it.name));
                let sketch = match (picks.iter().find_map(|pick| self.sketch_of(pick)), sketch) {
                    (Some(picked), _) => picked,
                    (None, Some(_)) => named()?,
                    // The engine takes the last one too.
                    (None, None) => self.sketches.last()?,
                };
                let area = picks.iter().find_map(|pick| match pick.item {
                    PickedItem::Region(at) => Some(point_on(sketch.plane, at)),
                    _ => None,
                });
                let anchor = area.or_else(|| {
                    let ends = sketch.segments().map(|segment| segment.start);
                    Some(engineering_workbench::camera::Extent::around(ends)?.middle())
                })?;
                Some((anchor, sketch.plane.normal()))
            }
            Along::Outward | Along::Inward => {
                let (index, point) = face?;
                let normal = self.normal_at(index, point)?;
                let is_outward = along == Along::Outward;
                Some((point, scaled(normal, if is_outward { 1. } else { -1. })))
            }
            Along::Plane => {
                if let Some((index, point)) = face {
                    return Some((point, self.normal_at(index, point)?));
                }
                let plane = match base? {
                    "XY" => Plane::GROUND,
                    "XZ" => return Some(([0.; 3], [0., 1., 0.])),
                    "YZ" => return Some(([0.; 3], [1., 0., 0.])),
                    name => self.planes.iter().find(|plane| plane.name == name)?.plane,
                };
                Some((plane.origin, plane.normal()))
            }
            Along::Edge => picks.iter().find_map(|pick| {
                let PickedItem::Edge { point, .. } = pick.item else {
                    return None;
                };
                let far = |segment: &Segment| {
                    let middle = scaled(add(segment.start, segment.end), 0.5);
                    let offset = subtract(middle, point);
                    dot(offset, offset)
                };
                let mut outline: Vec<_> = pick.outline.iter().collect();
                outline.sort_by(|one, other| far(one).total_cmp(&far(other)));
                let direction = outline.into_iter().find_map(|edge| self.round_from(edge))?;
                Some((point, direction))
            }),
        }
    }
}

impl PartCanvas {
    fn form_handle(&self, cx: &App) -> Option<Handle> {
        let form = self.form_in_use()?.read(cx);
        let (along, value) = form.sized(cx)?;
        let picks: Vec<_> = form.picks().cloned().collect();
        // A section can take away the face or a part of the edge.
        let parts = [self.seen_part(), self.part.clone()];
        let (anchor, direction) = parts.into_iter().flatten().find_map(|part| {
            part.place_for(along, &picks, form.chosen("sketch"), form.chosen("base"))
        })?;
        let share = match form.chosen("direction") {
            Some("negative") => -1.,
            // The size is that of both sides together.
            Some("symmetric") => 0.5,
            _ => 1.,
        };
        Some(Handle {
            sized: Sized::Form,
            anchor,
            direction: scaled(direction, share),
            value,
            along: Some(along),
        })
    }

    fn section_handle(&self) -> Option<Handle> {
        let section = self.section.as_ref()?;
        let middle = self.part.as_ref()?.solid_extent()?.middle();
        let depth = dot(subtract(middle, section.origin), section.normal);
        Some(Handle {
            sized: Sized::Section,
            anchor: subtract(middle, scaled(section.normal, depth)),
            direction: section.normal,
            value: section.distance,
            along: None,
        })
    }

    fn cage_handles(&self) -> impl Iterator<Item = Handle> {
        let anchor = self.cage_anchor().filter(|_| !self.tools.is_in_use());
        anchor.into_iter().flat_map(|(anchor, offset)| {
            // An arrow that is dragged keeps the others where they were.
            (0..3).map(move |index| {
                let direction = freeform::axis(index);
                let value = dot(offset, direction);
                let rest = subtract(offset, scaled(direction, value));
                Handle {
                    sized: Sized::Cage(index),
                    anchor: add(anchor, rest),
                    direction,
                    value,
                    along: None,
                }
            })
        })
    }

    pub(crate) fn handles(&self, cx: &App) -> Vec<Handle> {
        let Some(camera) = self.camera.filter(|_| !self.is_playing()) else {
            return Vec::new();
        };
        let handles = self
            .form_handle(cx)
            .into_iter()
            .chain(self.section_handle())
            .chain(self.cage_handles());
        handles
            .filter(|handle| handle.is_in_sight(&camera))
            .collect()
    }

    fn handle_at(&self, position: Point<Pixels>, cx: &App) -> Option<Handle> {
        let camera = self.camera?;
        let position = position - self.bounds.origin;
        let far = |handle: &Handle| handle.distance(position, &camera, self.bounds.size);
        self.handles(cx)
            .into_iter()
            .filter(|handle| far(handle) <= REACH)
            .min_by(|one, other| far(one).total_cmp(&far(other)))
    }

    /// Whether the pointer is on an arrow, or drags one.
    pub(crate) fn is_on_handle(&self) -> bool {
        self.is_over_handle || self.dragged.is_some()
    }

    pub(crate) fn hover_handle(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let is_over = self.handle_at(position, cx).is_some();
        if is_over != self.is_over_handle {
            self.is_over_handle = is_over;
            cx.notify();
        }
    }

    /// Takes a press of the mouse if it is on an arrow.
    pub(crate) fn press_handle(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        self.dragged = self.handle_at(position, cx).map(|handle| Dragged {
            handle,
            start: position,
        });
        let dragged = self.dragged.as_ref().map(|dragged| dragged.handle.sized);
        if matches!(dragged, Some(Sized::Cage(_))) {
            self.start_cage_arrow(position, cx);
        }
        cx.notify();
        self.dragged.is_some()
    }

    /// Follows the mouse. Returns whether it drags an arrow.
    pub(crate) fn move_handle(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        let (Some(dragged), Some(camera)) = (&self.dragged, self.camera) else {
            return false;
        };
        let handle = dragged.handle;
        let value = handle.dragged(position - dragged.start, &camera);
        match handle.sized {
            Sized::Form => {
                if let Some(form) = self.form_in_use().cloned() {
                    form.update(cx, |form, cx| form.set_size(value, cx));
                }
            }
            Sized::Cage(index) => self.move_cage(scaled(freeform::axis(index), value), cx),
            Sized::Section => {
                let mut section = self.section.clone();
                if let Some(section) = section.as_mut().filter(|it| it.distance != value) {
                    section.distance = value;
                    self.set_section(Some(section.clone()), cx);
                }
            }
        }
        true
    }

    pub(crate) fn release_handle(&mut self, cx: &mut Context<Self>) -> bool {
        cx.notify();
        let Some(dragged) = self.dragged.take() else {
            return false;
        };
        if matches!(dragged.handle.sized, Sized::Cage(_)) {
            self.release_cage(cx);
        }
        true
    }

    /// The size next to the arrow that is being dragged.
    pub(crate) fn dragged_size(&self, cx: &App) -> Option<(String, Point<Pixels>)> {
        let dragged = self.dragged.as_ref()?;
        let camera = self.camera?;
        let mut handles = self.handles(cx).into_iter();
        let handle = handles.find(|handle| handle.sized == dragged.handle.sized)?;
        let place = camera.shown_at(handle.tip(&camera), self.bounds.size);
        let text = format!("{} mm", rounded(handle.value.into()));
        Some((text, place + gpui::point(px(10.), px(-10.))))
    }
}
