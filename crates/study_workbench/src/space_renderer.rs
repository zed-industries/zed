use std::{mem, ptr::NonNull, sync::Arc};

use anyhow::{Context as _, Result, ensure};
use engineering_workbench::{
    camera::{Camera, Segment, Vector},
    depth_canvas::{DepthCanvas, Lines, Pipeline, View, draw_faces},
    native_canvas::{CanvasArea, CanvasRenderer, upload},
};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandEncoder, MTLDevice, MTLOrigin, MTLPixelFormat,
    MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLSize, MTLTexture,
    MTLTextureDescriptor,
};

use crate::{
    frame::StudyFrame,
    space::{Layer, Mesh, Space},
    tunnel,
};

/// In points of the screen.
const SMOKE_SIZE: f32 = 2.;
const PROBE_WIDTH: f32 = 2.5;
/// In cells.
const PROBE_REACH: f32 = 4.;

#[derive(Clone)]
pub struct Frame {
    pub shown: Arc<StudyFrame>,
    pub mesh: Arc<Mesh>,
    pub camera: Camera,
    pub background: [f32; 4],
    pub part: [f32; 4],
    pub walls: [f32; 4],
    pub smoke: [f32; 4],
    pub probe: [f32; 4],
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        let colors = |frame: &Self| {
            [
                frame.background,
                frame.part,
                frame.walls,
                frame.smoke,
                frame.probe,
            ]
        };
        Arc::ptr_eq(&self.shown, &other.shown)
            && Arc::ptr_eq(&self.mesh, &other.mesh)
            && self.camera == other.camera
            && colors(self) == colors(other)
    }
}

/// Matches `Sheet` in `space.metal`.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Sheet {
    corner: [f32; 4],
    across: [f32; 4],
    down: [f32; 4],
    cells: [f32; 2],
}

type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;
type Texture = Retained<ProtocolObject<dyn MTLTexture>>;

/// Draws a [`Space`] with Metal.
pub struct SpaceRenderer {
    canvas: DepthCanvas,
    sheet: Pipeline,
    shape: Option<Shape>,
    /// One for each layer.
    colors: Option<(Arc<StudyFrame>, Vec<Texture>)>,
}

struct Shape {
    mesh: Arc<Mesh>,
    vertices: Option<Buffer>,
    indices: Option<Buffer>,
}

impl CanvasRenderer for SpaceRenderer {
    type Frame = Frame;

    fn new() -> Result<Self> {
        let canvas = DepthCanvas::new(include_str!("space.metal"))?;
        Ok(Self {
            sheet: canvas.pipeline("sheet_vertex", "sheet_fragment")?,
            canvas,
            shape: None,
            colors: None,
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
        let space = frame.shown.space().context("there is no wind tunnel")?;
        let (commands, encoder) = self.canvas.begin(target, frame.background)?;
        let canvas = &self.canvas;
        let is_known = |shape: &Shape| Arc::ptr_eq(&shape.mesh, &frame.mesh);
        if !self.shape.as_ref().is_some_and(is_known) {
            self.shape = Some(Shape {
                vertices: upload(&canvas.device, &frame.mesh.vertices)?,
                indices: upload(&canvas.device, &frame.mesh.indices)?,
                mesh: frame.mesh.clone(),
            });
        }
        let is_known = |(shown, _): &(Arc<StudyFrame>, _)| Arc::ptr_eq(shown, &frame.shown);
        if !self.colors.as_ref().is_some_and(is_known) {
            let layers = space.layers.iter();
            let colors = layers.map(|layer| colors_of(&canvas.device, layer, space.view));
            self.colors = Some((frame.shown.clone(), colors.collect::<Result<_>>()?));
        }

        let corners = space.extent().corners();
        let view = View::new(&frame.camera, corners, area);
        if let Some(Shape {
            vertices: Some(vertices),
            indices: Some(indices),
            ..
        }) = &self.shape
        {
            // It has the same depth from both cameras, so the reach stays.
            let mut turned = View::new(&space.camera_for_shape(frame.camera), [], area);
            turned.reach = view.reach;
            turned.show(&encoder);
            encoder.setRenderPipelineState(&canvas.faces);
            // SAFETY: `Mesh` only names vertices that it has.
            unsafe { encoder.setVertexBuffer_offset_atIndex(Some(vertices), 0, 0) };
            let all = 0..frame.mesh.indices.len();
            draw_faces(&encoder, indices, all, frame.part);
        }
        view.show(&encoder);
        let colors = self.colors.iter().flat_map(|(_, colors)| colors);
        for (layer, colors) in space.layers.iter().zip(colors) {
            let extended = |[x, y, z]: Vector| [x, y, z, 0.];
            let sheet = Sheet {
                corner: extended(layer.corner),
                across: extended(layer.across),
                down: extended(layer.down),
                cells: [layer.width as f32, layer.height as f32],
            };
            encoder.setRenderPipelineState(&self.sheet);
            // SAFETY: Metal copies the bytes, and `Sheet` matches its shader
            // type. The shader makes the four corners itself.
            unsafe {
                let bytes = NonNull::from(&sheet).cast();
                encoder.setVertexBytes_length_atIndex(bytes, mem::size_of::<Sheet>(), 0);
                encoder.setFragmentTexture_atIndex(Some(colors), 0);
                encoder.drawPrimitives_vertexStart_vertexCount(
                    MTLPrimitiveType::TriangleStrip,
                    0,
                    4,
                );
            }
        }
        for lines in lines_of(space, frame) {
            canvas.draw_lines(&encoder, &lines, area)?;
        }
        encoder.endEncoding();
        Ok(commands)
    }
}

fn lines_of(space: &Space, frame: &Frame) -> [Lines; 3] {
    let corners = space.extent().corners();
    let edges = (0..corners.len()).flat_map(|corner| {
        let others = (0..3).map(move |axis| corner | 1 << axis);
        others
            .filter(move |other| *other != corner)
            .map(move |other| Segment {
                start: corners[corner],
                end: corners[other],
            })
    });
    let probe = (0..3).map(|axis| {
        let end = |far: f32| {
            let mut end = space.probe;
            end[axis] += far;
            end
        };
        Segment {
            start: end(-PROBE_REACH),
            end: end(PROBE_REACH),
        }
    });
    [
        Lines {
            segments: edges.collect(),
            color: frame.walls,
            width: 1.,
            on_top: false,
        },
        // A line without a length is a dot.
        Lines {
            segments: space
                .dots()
                .map(|dot| Segment {
                    start: dot,
                    end: dot,
                })
                .collect(),
            color: frame.smoke,
            width: SMOKE_SIZE,
            on_top: false,
        },
        Lines {
            segments: probe.collect(),
            color: frame.probe,
            width: PROBE_WIDTH,
            on_top: true,
        },
    ]
}

fn colors_of(
    device: &ProtocolObject<dyn MTLDevice>,
    layer: &Layer,
    view: tunnel::View,
) -> Result<Texture> {
    let (width, height) = (layer.width, layer.height);
    ensure!(
        width > 0 && height > 0 && layer.cells.len() == width * height,
        "the layer of the wind tunnel is not complete"
    );
    let pixels: Vec<[u8; 4]> = layer
        .cells
        .iter()
        .map(|cell| match cell.checked_sub(1) {
            Some(value) => {
                let [red, green, blue] = view.color(value).map(|channel| channel as u8);
                [red, green, blue, 255]
            }
            None => [0; 4],
        })
        .collect();
    let descriptor = MTLTextureDescriptor::new();
    // SAFETY: Neither side is zero.
    unsafe {
        descriptor.setWidth(width);
        descriptor.setHeight(height);
    }
    descriptor.setPixelFormat(MTLPixelFormat::RGBA8Unorm);
    let texture = device
        .newTextureWithDescriptor(&descriptor)
        .context("the graphics card has no room for the layer")?;
    let region = MTLRegion {
        origin: MTLOrigin { x: 0, y: 0, z: 0 },
        size: MTLSize {
            width,
            height,
            depth: 1,
        },
    };
    // SAFETY: There is one pixel for each cell of the region.
    unsafe {
        texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
            region,
            0,
            NonNull::from(pixels.as_slice()).cast(),
            width * mem::size_of::<[u8; 4]>(),
        );
    }
    Ok(texture)
}

#[cfg(test)]
mod tests {
    use engineering_workbench::native_canvas::picture;

    use super::*;
    use crate::space::tests::{from_the_front, space};

    #[test]
    fn test_draws_the_layer_the_probe_and_the_turned_blade() {
        let shown = |view: &str, turned: f32| {
            let mut space = space(view);
            space.turned = turned;
            let mesh = Mesh::new(space.shape.as_deref().unwrap());
            (Arc::new(StudyFrame::showing(space)), Arc::new(mesh))
        };
        let frame = |(shown, mesh), camera| Frame {
            shown,
            mesh,
            camera,
            background: [0., 0., 0., 1.],
            part: [1., 0., 0., 1.],
            walls: [0.; 4],
            smoke: [0., 0., 1., 1.],
            probe: [0., 1., 0., 1.],
        };
        let at = |pixels: &[[u8; 4]], x: usize, y: usize| pixels[y * 100 + x];

        // The front is the side that the flow comes from, so the blade is
        // before the layer, and the smoke is behind it.
        let camera = from_the_front(10.);
        let pixels = picture::<SpaceRenderer>(&frame(shown("Speed", 0.), camera), 100, 100);
        let pixels = pixels.unwrap();
        let layer = [37, 230, 250, 255];
        assert_eq!(at(&pixels, 80, 45), layer);
        assert_eq!(at(&pixels, 80, 85), [0, 0, 0, 255], "below the layer");
        let beside = Camera {
            target: [5., 7., 2.],
            right: [1., 0., 0.],
            ..camera
        };
        let pixels_beside = picture::<SpaceRenderer>(&frame(shown("Speed", 0.), beside), 100, 100);
        let second = at(&pixels_beside.unwrap(), 30, 45);
        assert!(second != layer && second != [0, 0, 0, 255], "{second:?}");
        assert_eq!(at(&pixels, 70, 55), layer, "the smoke is behind it");
        let [blue, green, red, _] = at(&pixels, 50, 36);
        assert!(red > 100 && blue == 0 && green == 0, "the blade is up");
        assert_eq!(at(&pixels, 30, 40), [0, 255, 0, 255], "the probe is on top");

        // A quarter of a turn takes the blade from up to the span.
        let turned = frame(shown("Speed", std::f32::consts::FRAC_PI_2), camera);
        let pixels = picture::<SpaceRenderer>(&turned, 100, 100).unwrap();
        let [blue, green, red, _] = at(&pixels, 36, 50);
        assert!(red > 100 && blue == 0 && green == 0, "the blade lies");
        assert_eq!(at(&pixels, 50, 36), layer);
    }
}
