use std::sync::Arc;

use anyhow::{Context as _, Result};
use engineering_workbench::{
    camera::Camera,
    depth_canvas::{DepthCanvas, Lines, View, draw_faces},
    native_canvas::{CanvasArea, CanvasRenderer, upload},
};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLDevice, MTLRenderCommandEncoder, MTLTexture,
};

use crate::part::Part;

#[derive(Clone)]
pub struct Frame {
    pub part: Arc<Part>,
    pub camera: Camera,
    pub background: [f32; 4],
    pub edge_color: [f32; 4],
    pub selected_faces: Vec<usize>,
    pub selection_color: [f32; 4],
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
            && self.lines == other.lines
    }
}

type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;

/// Draws a [`Part`] with Metal.
pub struct PartRenderer {
    canvas: DepthCanvas,
    uploaded: Option<UploadedPart>,
}

struct UploadedPart {
    part: Arc<Part>,
    vertices: Option<Buffer>,
    indices: Option<Buffer>,
    edges: Option<Buffer>,
}

impl CanvasRenderer for PartRenderer {
    type Frame = Frame;

    fn new() -> Result<Self> {
        Ok(Self {
            canvas: DepthCanvas::new("")?,
            uploaded: None,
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
        if !self
            .uploaded
            .as_ref()
            .is_some_and(|uploaded| Arc::ptr_eq(&uploaded.part, &frame.part))
        {
            self.uploaded = Some(UploadedPart {
                vertices: upload(&canvas.device, &frame.part.vertices)?,
                indices: upload(&canvas.device, &frame.part.indices)?,
                edges: upload(&canvas.device, &frame.part.edges)?,
                part: frame.part.clone(),
            });
        }
        let uploaded = self.uploaded.as_ref().context("there is nothing to draw")?;
        let corners = frame.part.extent().map(|extent| extent.corners());
        let lines = frame.lines.iter().flat_map(|lines| &lines.segments);
        let ends = lines.flat_map(|segment| [segment.start, segment.end]);
        let points = corners.into_iter().flatten().chain(ends);
        View::new(&frame.camera, points, area).show(&encoder);
        if let (Some(vertices), Some(indices)) = (&uploaded.vertices, &uploaded.indices) {
            encoder.setRenderPipelineState(&canvas.faces);
            // SAFETY: The shader reads the vertices that the indices name, and
            // `Part` checked that they exist.
            unsafe { encoder.setVertexBuffer_offset_atIndex(Some(vertices), 0, 0) };
            for body in &frame.part.bodies {
                draw_faces(&encoder, indices, body.indices.clone(), body.color);
            }
            for cap in &frame.part.caps {
                if let Some(body) = frame.part.bodies.get(cap.body) {
                    let color = mixed(body.color, frame.edge_color);
                    draw_faces(&encoder, indices, cap.indices.clone(), color);
                }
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
            let (count, width) = (frame.part.edges.len(), area.scale_factor);
            canvas.draw_segments(&encoder, edges, count, frame.edge_color, width);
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
}
