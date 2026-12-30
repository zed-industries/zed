//! Cuts a part open along a plane, to look inside. Only the picture is cut.

use std::collections::HashMap;

use engineering_workbench::{
    FieldEditor,
    camera::{Extent, Segment, Vector, Vertex, add, cross, dot, normalized, scaled, subtract},
    editable_value,
};
use gpui::{SharedString, Window};
use ui::prelude::*;

use crate::{
    PartCanvas,
    drawing::rounded,
    part::{Body, Cap, Face, Part},
    picking::{PickedItem, ends},
    step_inspector::row,
};

/// The planes to cut along, as a person knows them, and what they face.
const PLANES: [(&str, Vector); 3] = [
    ("Front", [0., 1., 0.]),
    ("Side", [1., 0., 0.]),
    ("Top", [0., 0., 1.]),
];

/// Where a part is cut, and which side is taken away.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    title: SharedString,
    pub origin: Vector,
    /// Has a length of one.
    pub normal: Vector,
    /// From the origin along the normal, in millimetres.
    pub distance: f32,
    /// Whether the side against the normal is taken away.
    is_flipped: bool,
}

impl Section {
    /// Through the middle of the part, without the side that a person sees.
    pub fn through(
        title: impl Into<SharedString>,
        origin: Vector,
        normal: Vector,
        extent: Extent,
        back: Vector,
    ) -> Self {
        let distance = dot(subtract(extent.middle(), origin), normal);
        Self {
            title: title.into(),
            origin,
            normal,
            distance: rounded(distance.into()) as f32,
            is_flipped: dot(normal, back) < 0.,
        }
    }

    /// What faces the side that is taken away, and where that side begins.
    fn limit(&self) -> (Vector, f32) {
        let side = if self.is_flipped { -1. } else { 1. };
        let normal = scaled(self.normal, side);
        (normal, dot(self.origin, normal) + self.distance * side)
    }

    pub fn cut(&self, part: &Part) -> Part {
        let (normal, limit) = self.limit();
        part.cut(normal, limit)
    }

    /// What is left of some lines.
    pub fn cut_lines(&self, lines: &[Segment]) -> Vec<Segment> {
        let (normal, limit) = self.limit();
        let height = |point: Vector| dot(point, normal) - limit;
        lines
            .iter()
            .filter_map(|line| clipped(line, &height))
            .collect()
    }
}

/// Where the line between two points crosses the plane. The order of the points
/// does not matter, so that neighbours meet exactly.
fn crossing(one: (Vector, f32), other: (Vector, f32)) -> (Vector, f32) {
    let ((inside, near), (outside, far)) = if one.1 < 0. {
        (one, other)
    } else {
        (other, one)
    };
    let share = near / (near - far);
    let point = add(inside, scaled(subtract(outside, inside), share));
    (point, if one.1 < 0. { share } else { 1. - share })
}

impl Part {
    /// The part without what lies further along the normal than the limit.
    /// Faces keep their places in the list, even if nothing is left of them.
    fn cut(&self, normal: Vector, limit: f32) -> Part {
        let height = |point: Vector| dot(point, normal) - limit;
        let mut cut = Part {
            vertices: self.vertices.clone(),
            sketches: self.sketches.clone(),
            active_sketch: self.active_sketch.clone(),
            planes: self.planes.clone(),
            pictures: self.pictures.clone(),
            clouds: self.clouds.clone(),
            ..Part::default()
        };
        let mut faces = self.faces.iter().peekable();
        for (index, body) in self.bodies.iter().enumerate() {
            let start = cut.indices.len();
            let mut outline = Vec::new();
            let mut sides: HashMap<_, usize> = HashMap::new();
            while let Some(face) = faces.next_if(|face| face.body == index) {
                let face_start = cut.indices.len();
                let corners = self.indices.get(face.indices.clone()).unwrap_or_default();
                for triangle in corners.as_chunks::<3>().0 {
                    outline.extend(cut.add_triangle(*triangle, &height));
                }
                let edge_start = cut.edges.len();
                for edge in self.edges.get(face.edges.clone()).unwrap_or_default() {
                    let [start, end] = ends(edge);
                    if start != end {
                        *sides.entry([start, end]).or_default() += 1;
                    }
                    cut.edges.extend(clipped(edge, &height));
                }
                cut.faces.push(Face {
                    body: index,
                    indices: face_start..cut.indices.len(),
                    edges: edge_start..cut.edges.len(),
                });
            }
            cut.bodies.push(Body {
                name: body.name.clone(),
                within: body.within.clone(),
                color: body.color,
                indices: start..cut.indices.len(),
            });
            // Only a solid has something inside. A surface has open edges.
            if sides.values().all(|count| count % 2 == 0) {
                cut.add_cap(index, &outline, normal);
            }
            cut.cut_edges.extend(outline);
        }
        cut
    }

    /// Adds what is left of a triangle, and returns where it was cut.
    fn add_triangle(
        &mut self,
        corners: [u32; 3],
        height: &impl Fn(Vector) -> f32,
    ) -> Option<Segment> {
        let vertices = corners.map(|corner| self.vertices.get(corner as usize).copied());
        let [Some(one), Some(two), Some(three)] = vertices else {
            return None;
        };
        let vertices = [one, two, three];
        let heights = vertices.map(|vertex| height(vertex.position));
        if heights.iter().all(|height| *height < 0.) {
            self.indices.extend(corners);
            return None;
        }
        if heights.iter().all(|height| *height >= 0.) {
            return None;
        }
        let mut kept = Vec::with_capacity(4);
        let mut ends = Vec::with_capacity(2);
        for index in 0..3 {
            let next = (index + 1) % 3;
            if heights[index] < 0. {
                kept.push(corners[index]);
            }
            if (heights[index] < 0.) != (heights[next] < 0.) {
                let (position, share) = crossing(
                    (vertices[index].position, heights[index]),
                    (vertices[next].position, heights[next]),
                );
                let turn = subtract(vertices[next].normal, vertices[index].normal);
                let normal = normalized(add(vertices[index].normal, scaled(turn, share)));
                kept.push(self.vertices.len() as u32);
                self.vertices.push(Vertex { position, normal });
                ends.push(position);
            }
        }
        if let [first, rest @ ..] = kept.as_slice() {
            for pair in rest.windows(2) {
                self.indices.extend([*first, pair[0], pair[1]]);
            }
        }
        match ends.as_slice() {
            [start, end] if start != end => Some(Segment {
                start: *start,
                end: *end,
            }),
            _ => None,
        }
    }

    /// Closes the cut of a body: everything between the first and the second
    /// line, the third and the fourth, and so on, seen across the plane.
    fn add_cap(&mut self, body: usize, outline: &[Segment], normal: Vector) {
        let Some(origin) = outline.first().map(|segment| segment.start) else {
            return;
        };
        let across = if normal[0].abs() < 0.9 {
            [1., 0., 0.]
        } else {
            [0., 1., 0.]
        };
        let right = normalized(cross(across, normal));
        let up = cross(normal, right);
        let flat = |point: Vector| {
            let offset = subtract(point, origin);
            [dot(offset, right), dot(offset, up)]
        };
        let mut lines: Vec<_> = outline
            .iter()
            .map(|segment| {
                let (start, end) = (flat(segment.start), flat(segment.end));
                if start[1] <= end[1] {
                    [start, end]
                } else {
                    [end, start]
                }
            })
            .collect();
        lines.sort_by(|one, other| one[0][1].total_cmp(&other[0][1]));
        let mut heights: Vec<_> = lines.iter().flatten().map(|[_, y]| *y).collect();
        heights.sort_by(f32::total_cmp);
        heights.dedup();
        let size = heights.last().zip(heights.first());
        // The strips overlap a little, which hides the seams between them.
        let overlap = size.map_or(0., |(last, first)| (last - first) * 1e-5);

        let start = self.indices.len();
        let mut waiting = lines.into_iter().peekable();
        let mut reached: Vec<[[f32; 2]; 2]> = Vec::new();
        for strip in heights.windows(2) {
            let (low, high) = (strip[0], strip[1]);
            reached.retain(|[_, end]| end[1] >= high);
            while let Some(line) = waiting.next_if(|[start, _]| start[1] <= low) {
                if line[1][1] >= high {
                    reached.push(line);
                }
            }
            let at = |[start, end]: &[[f32; 2]; 2], y: f32| {
                start[0] + (end[0] - start[0]) * (y - start[1]) / (end[1] - start[1])
            };
            let mut sides: Vec<_> = reached
                .iter()
                .map(|line| [at(line, low), at(line, high)])
                .collect();
            sides.sort_by(|one, other| (one[0] + one[1]).total_cmp(&(other[0] + other[1])));
            for pair in sides.as_chunks::<2>().0 {
                let [left, right_side] = pair;
                let corners = [
                    [left[0], low - overlap],
                    [right_side[0], low - overlap],
                    [right_side[1], high + overlap],
                    [left[1], high + overlap],
                ];
                let first = self.vertices.len() as u32;
                self.vertices.extend(corners.map(|[x, y]| Vertex {
                    position: add(origin, add(scaled(right, x), scaled(up, y))),
                    normal,
                }));
                let triangles = [0, 1, 2, 0, 2, 3].map(|corner| first + corner);
                self.indices.extend(triangles);
            }
        }
        self.caps.push(Cap {
            body,
            indices: start..self.indices.len(),
        });
    }
}

fn clipped(edge: &Segment, height: &impl Fn(Vector) -> f32) -> Option<Segment> {
    let (start, end) = (
        (edge.start, height(edge.start)),
        (edge.end, height(edge.end)),
    );
    match (start.1 < 0., end.1 < 0.) {
        (true, true) => Some(*edge),
        (false, false) => None,
        (true, false) => Some(Segment {
            start: edge.start,
            end: crossing(start, end).0,
        }),
        (false, true) => Some(Segment {
            start: crossing(start, end).0,
            end: edge.end,
        }),
    }
}

impl PartCanvas {
    pub(crate) fn toggle_section(&mut self, cx: &mut Context<Self>) {
        if self.refuses_on_sheet(cx) {
            return;
        }
        let section = match self.section {
            Some(_) => None,
            None => self
                .section_on_selection()
                .or_else(|| self.section_along(PLANES[0])),
        };
        self.set_section(section, cx);
    }

    pub(crate) fn set_section(&mut self, section: Option<Section>, cx: &mut Context<Self>) {
        self.section = section;
        self.section_distance = None;
        self.reopen_part(cx);
    }

    fn section_along(&self, (title, normal): (&'static str, Vector)) -> Option<Section> {
        let extent = self.part.as_ref()?.solid_extent()?;
        let back = self.camera?.back();
        Some(Section::through(title, [0.; 3], normal, extent, back))
    }

    fn section_on_selection(&self) -> Option<Section> {
        let part = self.part.as_ref()?;
        let PickedItem::Face {
            index,
            point,
            is_flat: true,
            snap: None,
            ..
        } = &self.tools.selection.last()?.item
        else {
            return None;
        };
        let normal = part.plane_of(*index, *point)?.normal();
        let back = self.camera?.back();
        let extent = part.solid_extent()?;
        Some(Section::through("Face", *point, normal, extent, back))
    }

    pub(crate) fn render_section(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let section = self.section.as_ref()?;
        let choice = |title: &'static str, cx: &mut Context<Self>| {
            Button::new(title, title)
                .label_size(LabelSize::Small)
                .style(ButtonStyle::Outlined)
                .selected_style(ButtonStyle::Filled)
                .toggle_state(section.title == title)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let plane = PLANES.into_iter().find(|(plane, _)| *plane == title);
                    let section = match plane {
                        Some(plane) => this.section_along(plane),
                        None => this.section_on_selection(),
                    };
                    if section.is_some() {
                        this.set_section(section, cx);
                    }
                }))
        };
        let mut planes = h_flex().w_full().flex_wrap().gap_1();
        for (title, _) in PLANES {
            planes = planes.child(choice(title, cx));
        }
        if section.title == "Face" || self.section_on_selection().is_some() {
            planes = planes.child(choice("Face", cx));
        }
        let distance = match &self.section_distance {
            Some(editing) => editing.render(cx, Self::commit_section, Self::cancel_section),
            None => {
                let shown = rounded(section.distance.into()).to_string();
                editable_value(
                    "section-distance",
                    Label::new(shown).size(LabelSize::Small),
                    cx,
                )
                .on_click(cx.listener(|this, _, window, cx| this.edit_section(window, cx)))
                .into_any_element()
            }
        };
        let flip = Button::new("section-flip", "Flip")
            .label_size(LabelSize::Small)
            .on_click(cx.listener(|this, _, _, cx| {
                let mut section = this.section.clone();
                if let Some(section) = &mut section {
                    section.is_flipped = !section.is_flipped;
                }
                this.set_section(section, cx);
            }));
        let close = Button::new("section-close", "Close Section")
            .label_size(LabelSize::Small)
            .on_click(cx.listener(|this, _, _, cx| this.set_section(None, cx)));
        Some(
            v_flex()
                .debug_selector(|| "section-panel".into())
                .w_full()
                .gap_1()
                .pb_2()
                .child(Label::new("Section View"))
                .child(planes)
                .child(row("Distance", distance, cx))
                .child(h_flex().gap_1().child(flip).child(close))
                .into_any_element(),
        )
    }

    pub(crate) fn edit_section(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(section) = &self.section else {
            return;
        };
        self.section_distance = Some(FieldEditor::open(
            0,
            rounded(section.distance.into()).to_string(),
            window,
            cx,
            Self::commit_section,
        ));
        cx.notify();
    }

    fn commit_section(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.section_distance.take() else {
            return;
        };
        let mut section = self.section.clone();
        if let Some(section) = &mut section
            && let Ok(distance) = editing.text(cx).trim().parse::<f32>()
            && distance.is_finite()
        {
            section.distance = distance;
        }
        self.set_section(section, cx);
    }

    fn cancel_section(&mut self, cx: &mut Context<Self>) {
        self.section_distance = None;
        cx.notify();
    }
}

#[cfg(test)]
pub mod tests {
    use engineering_workbench::camera::Ray;

    use super::*;

    impl Part {
        pub fn cap_area(&self) -> f32 {
            let indices = self.caps.iter().flat_map(|cap| cap.indices.clone());
            let corners: Vec<_> = indices
                .map(|index| self.vertices[self.indices[index] as usize].position)
                .collect();
            let areas = corners.as_chunks::<3>().0.iter().map(|[one, two, three]| {
                let across = cross(subtract(*two, *one), subtract(*three, *one));
                dot(across, across).sqrt() / 2.
            });
            areas.sum()
        }
    }

    /// Cubes around the origin with these halves of a side, as one body.
    pub fn cubes(halves: &[f32]) -> Part {
        let mut part = Part::default();
        for half in halves {
            for axis in 0..3 {
                for side in [-1., 1.] {
                    let place = |x: f32, y: f32| {
                        let mut point = [0.; 3];
                        point[axis] = side * half;
                        point[(axis + 1) % 3] = x * half;
                        point[(axis + 2) % 3] = y * half;
                        point
                    };
                    let mut normal = [0.; 3];
                    normal[axis] = side;
                    let corners = [
                        place(-1., -1.),
                        place(1., -1.),
                        place(1., 1.),
                        place(-1., 1.),
                    ];
                    let first = part.vertices.len() as u32;
                    let (indices, edges) = (part.indices.len(), part.edges.len());
                    part.vertices
                        .extend(corners.map(|position| Vertex { position, normal }));
                    part.indices
                        .extend([0, 1, 2, 0, 2, 3].map(|corner| first + corner));
                    part.edges.extend((0..4).map(|corner| Segment {
                        start: corners[corner],
                        end: corners[(corner + 1) % 4],
                    }));
                    part.faces.push(Face {
                        body: 0,
                        indices: indices..part.indices.len(),
                        edges: edges..part.edges.len(),
                    });
                }
            }
        }
        part.bodies.push(Body {
            name: "Body1".into(),
            within: Vec::new(),
            color: [1., 0., 0., 1.],
            indices: 0..part.indices.len(),
        });
        part
    }

    #[test]
    fn test_closes_the_cut_but_not_the_hole() {
        let part = cubes(&[10., 4.]);
        for normal in [
            [0., 0., 1.],
            [0., -1., 0.],
            [1., 0., 0.],
            normalized([1., 0., 1.]),
        ] {
            let cut = part.cut(normal, 1.);
            assert_eq!(cut.faces.len(), 12);
            let is_straight = normal.contains(&1.) || normal.contains(&-1.);
            if is_straight {
                assert!((cut.cap_area() - (400. - 64.)).abs() < 0.1);
            }
            let used = cut.indices.iter().map(|index| {
                let vertex = cut.vertices[*index as usize];
                dot(vertex.position, normal)
            });
            assert!(used.fold(f32::MIN, f32::max) < 1.001);
        }
        assert_eq!(part.cut([0., 0., 1.], 10.5).cap_area(), 0.);
        assert!(part.cut([0., 0., 1.], -10.5).indices.is_empty());
    }

    #[test]
    fn test_nothing_shows_through_the_cut() {
        let cut = cubes(&[10., 4.]).cut([0., 0., 1.], 0.);
        let down = |x: f32| Ray {
            origin: [x, 0., 50.],
            direction: [0., 0., -1.],
        };
        assert!(cut.face_at(down(7.)).is_none());
        let (_, point) = cut.face_at(down(1.)).unwrap();
        assert_eq!(point[2], -4.);
        let (face, point) = cut.surface_at(down(7.)).unwrap();
        assert!(face.is_none() && point[2].abs() < 1e-3);
    }

    #[test]
    fn test_a_surface_stays_open() {
        let mut part = cubes(&[10.]);
        part.faces.pop();
        assert!(part.cut([0., 1., 0.], 0.).caps.is_empty());
        assert_eq!(part.cut([0., 1., 0.], 0.).cut_edges.len(), 6);
    }

    #[test]
    fn test_takes_away_the_side_that_faces_the_person() {
        let part = cubes(&[10.]);
        let extent = part.solid_extent().unwrap();
        for back in [[0., -1., 0.2], [0., 1., 0.2]] {
            let section = Section::through("Front", [0.; 3], [0., 1., 0.], extent, back);
            let cut = section.cut(&part);
            let used = cut.indices.iter();
            let middle: f32 = used
                .map(|index| cut.vertices[*index as usize].position[1])
                .sum();
            assert!(middle * back[1] < 0.);
        }
    }
}
