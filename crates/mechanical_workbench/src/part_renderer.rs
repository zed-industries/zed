use std::{ops::Range, sync::Arc};

use anyhow::{Context as _, Result};
use engineering_workbench::{
    camera::{Camera, Placement, subtract},
    depth_canvas::{DepthCanvas, Lines, Pipeline, View, draw_faces},
    native_canvas::{CanvasArea, CanvasRenderer, upload},
};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLDevice, MTLRenderCommandEncoder, MTLTexture,
};

use crate::part::Part;

/// Tells how the surface runs, in place of the colours of the bodies.
const SHADERS: &str = r#"
fragment float4 draft_fragment(FaceVertex in [[stage_in]],
                               constant float4 &color [[buffer(0)]],
                               constant View &view [[buffer(1)]]) {
    float3 normal = normalize(in.normal);
    float slope = asin(clamp(normal.z, -1.0, 1.0)) * 180.0 / M_PI_F;
    // A hair less, so that a face with exactly this much counts.
    float limit = color.x - 0.01;
    float3 shade = float3(0.85, 0.22, 0.2);
    if (slope >= limit) {
        shade = float3(0.25, 0.7, 0.35);
    } else if (slope <= -limit) {
        shade = float3(0.25, 0.45, 0.9);
    }
    float3 light = normalize(view.back.xyz + 0.5 * view.up.xyz - 0.35 * view.right.xyz);
    return float4(shade * (0.6 + 0.4 * abs(dot(normal, light))), 1.0);
}

fragment float4 zebra_fragment(FaceVertex in [[stage_in]],
                               constant float4 &color [[buffer(0)]],
                               constant View &view [[buffer(1)]]) {
    float3 mirrored = reflect(-view.back.xyz, normalize(in.normal));
    // Long lamps far away, as they would show in polished metal.
    float across = asin(clamp(dot(mirrored, view.up.xyz), -1.0, 1.0)) / M_PI_F;
    float wave = sin(across * color.x * 2.0 * M_PI_F);
    float soft = max(fwidth(wave), 1e-4);
    return float4(float3(smoothstep(-soft, soft, wave) * 0.9 + 0.05), 1.0);
}

fragment float4 curvature_fragment(FaceVertex in [[stage_in]],
                                   constant float4 &color [[buffer(0)]],
                                   constant View &view [[buffer(1)]]) {
    float3 normal = normalize(in.normal);
    // How far the surface runs from pixel to pixel, also away from the person.
    float2 deeper = float2(dfdx(in.position.z), dfdy(in.position.z)) * 2.0 * view.reach;
    float2 run = length(float2(1.0 / view.scale, 0.0)) + abs(deeper);
    float2 turn = float2(length(dfdx(normal)), length(dfdy(normal)));
    float bend = clamp(max(turn.x / run.x, turn.y / run.y) * color.x, 0.0, 1.0);
    float3 shade = bend < 0.5
        ? mix(float3(0.25, 0.45, 0.9), float3(0.3, 0.75, 0.4), bend * 2.0)
        : mix(float3(0.3, 0.75, 0.4), float3(0.9, 0.25, 0.2), bend * 2.0 - 1.0);
    float3 light = normalize(view.back.xyz + 0.5 * view.up.xyz - 0.35 * view.right.xyz);
    return float4(shade * (0.6 + 0.4 * abs(dot(normal, light))), 1.0);
}

fragment float4 surroundings_fragment(FaceVertex in [[stage_in]],
                                      constant float4 &color [[buffer(0)]],
                                      constant View &view [[buffer(1)]]) {
    float3 mirrored = reflect(-view.back.xyz, normalize(in.normal));
    // A bright room with a dark floor and tall windows all around.
    float3 sky = mix(float3(0.62, 0.7, 0.8), float3(0.95, 0.97, 1.0), saturate(mirrored.z));
    float3 ground = mix(float3(0.36, 0.33, 0.3), float3(0.12, 0.11, 0.1), saturate(-mirrored.z));
    float3 shade = mix(ground, sky, smoothstep(-0.03, 0.03, mirrored.z));
    float around = atan2(mirrored.y, mirrored.x) / (2.0 * M_PI_F) * color.x;
    float is_window = smoothstep(0.28, 0.24, abs(fract(around) - 0.5))
        * smoothstep(0.1, 0.14, mirrored.z) * smoothstep(0.7, 0.66, mirrored.z);
    return float4(mix(shade, float3(1.0), is_window * 0.85), 1.0);
}
"#;
/// The least slope with which a part leaves its mold, in degrees.
pub const LEAST_DRAFT: f32 = 1.;
const STRIPES: f32 = 12.;
const WINDOWS: f32 = 6.;
/// The radius that shows as tight, as a share of the size of the part.
const TIGHT: f32 = 0.1;

/// What the colours of the faces tell.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Shading {
    #[default]
    Plain,
    /// Each body in a colour of its own.
    Bodies,
    /// Whether a face lets go of a mold that opens up and down.
    Draft,
    /// Stripes that break where a surface is not smooth.
    Zebra,
    /// From flat to tightly bent.
    Curvature,
    /// As if it were polished and stood in a bright room.
    Surroundings,
}

/// Colours that are easy to tell apart, also next to each other.
pub const BODY_COLORS: [[f32; 4]; 8] = [
    [0.35, 0.6, 0.85, 1.],
    [0.9, 0.6, 0.25, 1.],
    [0.4, 0.72, 0.45, 1.],
    [0.8, 0.42, 0.42, 1.],
    [0.62, 0.5, 0.8, 1.],
    [0.85, 0.8, 0.35, 1.],
    [0.35, 0.75, 0.75, 1.],
    [0.85, 0.55, 0.75, 1.],
];

/// What a check found, in colours of its own.
#[derive(Clone, Default, PartialEq)]
pub struct Marks {
    pub faces: Vec<usize>,
    pub face_color: [f32; 4],
    pub bodies: Vec<usize>,
    pub body_color: [f32; 4],
    /// Faces that each have a colour with a meaning.
    pub colored_faces: Vec<(usize, [f32; 4])>,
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
    pub shading: Shading,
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
            && self.shading == other.shading
            && self.lines == other.lines
    }
}

type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;

/// Draws a [`Part`] with Metal.
pub struct PartRenderer {
    canvas: DepthCanvas,
    draft: Pipeline,
    zebra: Pipeline,
    curvature: Pipeline,
    surroundings: Pipeline,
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
        let canvas = DepthCanvas::new(SHADERS)?;
        Ok(Self {
            draft: canvas.pipeline("face_vertex", "draft_fragment")?,
            zebra: canvas.pipeline("face_vertex", "zebra_fragment")?,
            curvature: canvas.pipeline("face_vertex", "curvature_fragment")?,
            surroundings: canvas.pipeline("face_vertex", "surroundings_fragment")?,
            canvas,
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
            let (pipeline, setting) = match frame.shading {
                Shading::Plain | Shading::Bodies => (&canvas.faces, None),
                Shading::Draft => (&self.draft, Some(LEAST_DRAFT)),
                Shading::Zebra => (&self.zebra, Some(STRIPES)),
                Shading::Curvature => {
                    let size = frame.part.extent().map_or(1., |extent| {
                        let sides = subtract(extent.max, extent.min);
                        sides.into_iter().fold(0., f32::max)
                    });
                    (&self.curvature, Some(size * TIGHT))
                }
                Shading::Surroundings => (&self.surroundings, Some(WINDOWS)),
            };
            encoder.setRenderPipelineState(pipeline);
            // SAFETY: The shader reads the vertices that the indices name, and
            // `Part` checked that they exist.
            unsafe { encoder.setVertexBuffer_offset_atIndex(Some(vertices), 0, 0) };
            for (index, body) in frame.part.bodies.iter().enumerate() {
                view_of(index).show(&encoder);
                let is_marked = frame.marks.bodies.contains(&index);
                let own = BODY_COLORS[index % BODY_COLORS.len()];
                let color = match (setting, frame.shading) {
                    (Some(setting), _) => [setting, 0., 0., 0.],
                    _ if is_marked => frame.marks.body_color,
                    (None, Shading::Bodies) => own,
                    _ => body.color,
                };
                draw_faces(&encoder, indices, body.indices.clone(), color);
            }
            encoder.setRenderPipelineState(&canvas.faces);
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
            for (face, color) in &frame.marks.colored_faces {
                if let Some(face) = frame.part.faces.get(*face) {
                    draw_faces(&encoder, indices, face.indices.clone(), *color);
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
        camera::{Plane, Segment, normalized},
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
            shading: Shading::Plain,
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
    fn test_colors_tell_how_the_surface_runs() {
        let part = Arc::new(crate::section::tests::cubes(&[20.]));
        let mut frame = Frame {
            part,
            camera: Camera::facing(Plane::GROUND, 2.),
            background: [0., 0., 0., 1.],
            edge_color: [0.; 4],
            selected_faces: Vec::new(),
            selection_color: [0., 1., 0., 1.],
            outlined: vec![false],
            placements: Vec::new(),
            removed: None,
            removal_color: [1., 0., 0., 0.5],
            marks: Marks::default(),
            shading: Shading::Draft,
            lines: Vec::new(),
        };
        let middle = |frame: &Frame| picture::<PartRenderer>(frame, 100, 100).unwrap()[5050];
        let [blue, green, red, _] = middle(&frame);
        assert!(green > red && green > blue, "the top looks up");
        frame.camera.look_from([0., -1., 0.]);
        let [blue, green, red, _] = middle(&frame);
        assert!(red > green && red > blue, "a side does not slope");
        frame.camera.look_from([0., 0., -1.]);
        let [blue, green, red, _] = middle(&frame);
        assert!(blue > green && blue > red, "the bottom looks down");

        // A flat face mirrors one place, so it has one colour throughout.
        frame.shading = Shading::Zebra;
        let [blue, green, red, _] = middle(&frame);
        assert!(blue == green && green == red);
        frame.shading = Shading::Bodies;
        let [blue, _, red, _] = middle(&frame);
        assert!(blue > red);

        frame.shading = Shading::Surroundings;
        frame.camera.look_from([0., 0., 1.]);
        let sky: u32 = middle(&frame)[..3].iter().map(|it| u32::from(*it)).sum();
        frame.camera.look_from([0., 0., -1.]);
        let floor: u32 = middle(&frame)[..3].iter().map(|it| u32::from(*it)).sum();
        assert!(sky > floor + 300, "{sky} and {floor}");

        frame.shading = Shading::Curvature;
        let [flat_blue, flat_green, ..] = middle(&frame);
        assert!(flat_blue > flat_green);
        let mut bent = crate::section::tests::cubes(&[20.]);
        for corner in &mut bent.vertices {
            corner.normal = normalized(corner.position);
        }
        frame.part = Arc::new(bent);
        let [blue, green, ..] = middle(&frame);
        assert!(blue < flat_blue && green > flat_green);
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
            shading: Shading::Plain,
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
            shading: Shading::Plain,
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
            shading: Shading::Plain,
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
