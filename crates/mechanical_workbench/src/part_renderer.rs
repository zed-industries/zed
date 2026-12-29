use std::{ops::Range, sync::Arc};

use anyhow::{Context as _, Result};
use engineering_workbench::{
    camera::{Camera, Placement},
    depth_canvas::{DepthCanvas, Lines, View, draw_faces},
    native_canvas::{CanvasArea, CanvasRenderer, upload},
};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLDevice, MTLRenderCommandEncoder, MTLTexture,
};

use crate::part::Part;

/// What a check found, in colours of its own.
#[derive(Clone, Default, PartialEq)]
pub struct Marks {
    pub faces: Vec<usize>,
    pub face_color: [f32; 4],
    pub bodies: Vec<usize>,
    pub body_color: [f32; 4],
}

#[derive(Clone)]
pub struct Frame {
    pub part: Arc<Part>,
    pub camera: Camera,
    pub background: [f32; 4],
    pub edge_color: [f32; 4],
    pub selected_faces: Vec<usize>,
    pub selection_color: [f32; 4],
    /// Whether the outlines of a body show, by its place in the list.
    pub outlined: Vec<bool>,
    /// Where the bodies are during a motion, seen from where the part has them.
    /// Empty when nothing moves.
    pub placements: Vec<Placement>,
    /// What a cut would take away, drawn see-through.
    pub removed: Option<Arc<Part>>,
    pub removal_color: [f32; 4],
    pub marks: Marks,
    /// The grid, the sketches and what is being drawn.
    pub lines: Vec<Lines>,
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.part, &other.part)
            && self.camera == other.camera
            && self.background == other.background
            && self.edge_color == other.edge_color
            && self.selected_faces == other.selected_faces
            && self.selection_color == other.selection_color
            && self.outlined == other.outlined
            && self.placements == other.placements
            && self.removed.as_ref().map(Arc::as_ptr) == other.removed.as_ref().map(Arc::as_ptr)
            && self.removal_color == other.removal_color
            && self.marks == other.marks
            && self.lines == other.lines
    }
}

type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;

/// Draws a [`Part`] with Metal.
pub struct PartRenderer {
    canvas: DepthCanvas,
    uploaded: Option<UploadedPart>,
    removed: Option<UploadedPart>,
}

struct UploadedPart {
    part: Arc<Part>,
    vertices: Option<Buffer>,
    indices: Option<Buffer>,
    edges: Option<Buffer>,
    /// The edges of each body.
    body_edges: Vec<Range<usize>>,
}

impl UploadedPart {
    /// Uploads a part, unless `slot` has it already.
    fn keep<'a>(
        slot: &'a mut Option<Self>,
        part: &Arc<Part>,
        device: &ProtocolObject<dyn MTLDevice>,
    ) -> Result<&'a Self> {
        let is_known = |uploaded: &Self| Arc::ptr_eq(&uploaded.part, part);
        if !slot.as_ref().is_some_and(is_known) {
            *slot = Some(Self {
                vertices: upload(device, &part.vertices)?,
                indices: upload(device, &part.indices)?,
                edges: upload(device, &part.edges)?,
                body_edges: part.body_edges(),
                part: part.clone(),
            });
        }
        slot.as_ref().context("there is nothing to draw")
    }
}

impl CanvasRenderer for PartRenderer {
    type Frame = Frame;

    fn new() -> Result<Self> {
        Ok(Self {
            canvas: DepthCanvas::new("")?,
            uploaded: None,
            removed: None,
        })
    }

    fn device(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.canvas.device
    }

    fn draw(
        &mut self,
        frame: &Frame,
        area: CanvasArea,
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>> {
        let (commands, encoder) = self.canvas.begin(target, frame.background)?;
        let canvas = &self.canvas;
        let uploaded = UploadedPart::keep(&mut self.uploaded, &frame.part, &canvas.device)?;
        let shown = [Some(&frame.part), frame.removed.as_ref()];
        let extents = shown.into_iter().flatten().filter_map(|part| part.extent());
        let corners = extents.map(|extent| extent.corners());
        let lines = frame.lines.iter().flat_map(|lines| &lines.segments);
        let ends = lines.flat_map(|segment| [segment.start, segment.end]);
        let corners: Vec<_> = corners.flatten().collect();
        let moved = frame.placements.iter();
        let moved = moved.flat_map(|placement| corners.iter().map(|it| placement.point(*it)));
        let points = corners.iter().copied().chain(moved).chain(ends);
        let view = View::new(&frame.camera, points, area);
        let view_of = |body: usize| match frame.placements.get(body) {
            Some(placement) => view.placed(placement),
            None => view,
        };
        view.show(&encoder);
        if let (Some(vertices), Some(indices)) = (&uploaded.vertices, &uploaded.indices) {
            encoder.setRenderPipelineState(&canvas.faces);
            // SAFETY: The shader reads the vertices that the indices name, and
            // `Part` checked that they exist.
            unsafe { encoder.setVertexBuffer_offset_atIndex(Some(vertices), 0, 0) };
            for (index, body) in frame.part.bodies.iter().enumerate() {
                view_of(index).show(&encoder);
                let is_marked = frame.marks.bodies.contains(&index);
                let color = match is_marked {
                    true => frame.marks.body_color,
                    false => body.color,
                };
                draw_faces(&encoder, indices, body.indices.clone(), color);
            }
            view.show(&encoder);
            for cap in &frame.part.caps {
                if let Some(body) = frame.part.bodies.get(cap.body) {
                    let color = mixed(body.color, frame.edge_color);
                    draw_faces(&encoder, indices, cap.indices.clone(), color);
                }
            }
            let marked = frame.marks.faces.iter();
            for face in marked.filter_map(|face| frame.part.faces.get(*face)) {
                let color = frame.marks.face_color;
                draw_faces(&encoder, indices, face.indices.clone(), color);
            }
            let selected = frame.selected_faces.iter();
            for face in selected.filter_map(|face| frame.part.faces.get(*face)) {
                let color = frame.selection_color;
                draw_faces(&encoder, indices, face.indices.clone(), color);
            }
        }
        for lines in &frame.lines {
            canvas.draw_lines(&encoder, lines, area)?;
        }
        if let Some(edges) = &uploaded.edges {
            let bodies = uploaded.body_edges.iter().zip(&frame.outlined);
            for (index, (range, is_outlined)) in bodies.enumerate() {
                if *is_outlined {
                    view_of(index).show(&encoder);
                    let (color, width) = (frame.edge_color, area.scale_factor);
                    canvas.draw_segments(&encoder, edges, range.clone(), color, width);
                }
            }
            view.show(&encoder);
        }
        if let Some(removed) = &frame.removed {
            let uploaded = UploadedPart::keep(&mut self.removed, removed, &canvas.device)?;
            if let (Some(vertices), Some(indices)) = (&uploaded.vertices, &uploaded.indices) {
                canvas.begin_overlay(&encoder);
                // SAFETY: As above.
                unsafe { encoder.setVertexBuffer_offset_atIndex(Some(vertices), 0, 0) };
                let all = 0..removed.indices.len();
                draw_faces(&encoder, indices, all, frame.removal_color);
            }
        }
        encoder.endEncoding();
        Ok(commands)
    }
}

/// Tells where a body is cut from the faces next to it.
fn mixed(body: [f32; 4], edge: [f32; 4]) -> [f32; 4] {
    let [red, green, blue, _] = std::array::from_fn(|side| body[side] * 0.6 + edge[side] * 0.4);
    [red, green, blue, body[3]]
}

#[cfg(test)]
pub mod tests {
    use engineering_workbench::{
        camera::{Plane, Segment},
        native_canvas::picture,
    };
    use serde_json::json;

    use super::*;
    use crate::part::tests::scene;

    #[test]
    fn test_draws_faces_lines_and_the_selection_in_depth() {
        let part = Part::read(&scene(json!({ "active_sketch": null }))).unwrap();
        // From above, one pixel per half millimetre, around the origin.
        let line = |height: f32, on_top| Lines {
            segments: vec![Segment {
                start: [-40., 5., height],
                end: [40., 5., height],
            }],
            color: [0., 0., 1., 1.],
            width: 4.,
            on_top,
        };
        let mut frame = Frame {
            part: Arc::new(part),
            camera: Camera::facing(Plane::GROUND, 2.),
            background: [0., 0., 0., 1.],
            edge_color: [1., 1., 1., 1.],
            selected_faces: Vec::new(),
            selection_color: [0., 1., 0., 1.],
            outlined: vec![true; 2],
            placements: Vec::new(),
            removed: None,
            removal_color: [1., 0., 0., 0.5],
            marks: Marks::default(),
            lines: vec![line(0., false)],
        };
        let at = |pixels: &[[u8; 4]], x: usize, y: usize| pixels[y * 100 + x];
        // The top face spans 50..90 to the right and 10..50 downwards.
        let pixels = picture::<PartRenderer>(&frame, 100, 100).unwrap();
        let [blue, green, red, _] = at(&pixels, 70, 30);
        assert!(red > 150 && green == 0 && blue == 0);
        assert_eq!(at(&pixels, 20, 40), [255, 0, 0, 255], "the line beside");
        assert_eq!(at(&pixels, 70, 40)[0], 0, "the line under the face");
        assert_eq!(at(&pixels, 20, 80), [0, 0, 0, 255]);
        let [blue, green, red, _] = at(&pixels, 90, 30);
        assert!(blue > 60 && green > 60 && red > 60, "the edge");

        frame.lines = vec![line(0., true)];
        frame.selected_faces = vec![0];
        let pixels = picture::<PartRenderer>(&frame, 100, 100).unwrap();
        assert_eq!(at(&pixels, 70, 40), [255, 0, 0, 255]);
        let [blue, green, red, _] = at(&pixels, 70, 30);
        assert!(green > 150 && red == 0 && blue == 0);

        frame.selected_faces.clear();
        for marks in [
            Marks {
                faces: vec![0],
                face_color: [0., 0., 1., 1.],
                ..Marks::default()
            },
            Marks {
                bodies: vec![0],
                body_color: [0., 0., 1., 1.],
                ..Marks::default()
            },
        ] {
            frame.marks = marks;
            let pixels = picture::<PartRenderer>(&frame, 100, 100).unwrap();
            let [blue, green, red, _] = at(&pixels, 70, 30);
            assert!(blue > 150 && red == 0 && green == 0);
        }
    }

    #[test]
    fn test_draws_bodies_where_a_motion_puts_them() {
        let part = Arc::new(crate::section::tests::cubes(&[20.]));
        let mut frame = Frame {
            part,
            camera: Camera::facing(Plane::GROUND, 1.),
            background: [0., 0., 0., 1.],
            edge_color: [0., 0., 1., 1.],
            selected_faces: Vec::new(),
            selection_color: [0., 1., 0., 1.],
            outlined: vec![true],
            placements: Vec::new(),
            removed: None,
            removal_color: [1., 0., 0., 0.5],
            marks: Marks::default(),
            lines: Vec::new(),
        };
        let draw = |frame: &Frame| picture::<PartRenderer>(frame, 200, 200).unwrap();
        // The columns where the body shows in the middle row, first and last.
        let reach = |pixels: &[[u8; 4]], row: usize| {
            let row = pixels[row * 200..][..200].iter();
            let mut shown = row.enumerate().filter(|(_, pixel)| pixel[..3] != [0; 3]);
            let first = shown.next().map(|(column, _)| column);
            first.map(|first| (first, shown.next_back().unwrap().0))
        };
        let still = reach(&draw(&frame), 100).unwrap();
        // A quarter turn around the origin, and then to the right.
        frame.placements = vec![Placement {
            columns: [[0., 1., 0.], [-1., 0., 0.], [0., 0., 1.]],
            origin: [50., 0., 0.],
        }];
        let moved = reach(&draw(&frame), 100).unwrap();
        assert_eq!((still.0 + 50, still.1 + 50), moved);
        let has_edges = |pixels: &[[u8; 4]]| pixels.iter().any(|pixel| pixel[0] > 60);
        assert!(has_edges(&draw(&frame)));
        frame.outlined = vec![false];
        assert!(!has_edges(&draw(&frame)));
    }

    #[test]
    fn test_draws_what_a_section_opens() {
        let part = crate::section::tests::cubes(&[20., 8.]);
        let extent = part.solid_extent().unwrap();
        let section =
            crate::section::Section::through("Top", [0.; 3], [0., 0., 1.], extent, [0., 0., 1.]);
        let frame = Frame {
            part: Arc::new(section.cut(&part)),
            camera: Camera::facing(Plane::GROUND, 2.),
            background: [0., 0., 0., 1.],
            edge_color: [1., 1., 1., 1.],
            selected_faces: Vec::new(),
            selection_color: [0., 1., 0., 1.],
            outlined: vec![true; 2],
            placements: Vec::new(),
            removed: None,
            removal_color: [1., 0., 0., 0.5],
            marks: Marks::default(),
            lines: Vec::new(),
        };
        let pixels = picture::<PartRenderer>(&frame, 100, 100).unwrap();
        let at = |x: usize, y: usize| pixels[y * 100 + x];
        // Everywhere on the wall, without a seam.
        for y in 15..85 {
            for x in [15, 25, 75, 85] {
                let [blue, green, red, _] = at(x, y);
                assert!(red > 150 && green > 60 && blue == green, "at {x}, {y}");
            }
        }
        let [blue, green, red, _] = at(50, 40);
        assert!(red > 100 && green == 0 && blue == 0, "the hole");
        assert_eq!(at(5, 5), [0, 0, 0, 255]);
    }

    #[test]
    fn test_draws_what_a_cut_takes_away_see_through() {
        let part = Arc::new(Part::read(&scene(json!({ "active_sketch": null }))).unwrap());
        let mut frame = Frame {
            part: part.clone(),
            camera: Camera::facing(Plane::GROUND, 2.),
            background: [0., 0., 1., 1.],
            edge_color: [1., 1., 1., 1.],
            selected_faces: vec![0],
            selection_color: [0., 1., 0., 1.],
            outlined: vec![true; 2],
            placements: Vec::new(),
            removed: None,
            removal_color: [1., 0., 0., 0.5],
            marks: Marks::default(),
            lines: Vec::new(),
        };
        let at = |pixels: &[[u8; 4]]| pixels[30 * 100 + 70];
        let whole = at(&picture::<PartRenderer>(&frame, 100, 100).unwrap());
        // It touches the face that is there already, and still shows.
        frame.removed = Some(part);
        let [blue, green, red, _] = at(&picture::<PartRenderer>(&frame, 100, 100).unwrap());
        assert!(red > 80 && blue == 0, "{red}");
        assert!(
            green > 60 && green < whole[1] - 40,
            "{green} of {}",
            whole[1]
        );
    }
}
