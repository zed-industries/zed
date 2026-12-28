use std::{mem, ptr::NonNull, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use engineering_workbench::native_canvas::{
    CanvasArea, CanvasRenderer, PIXEL_FORMAT, SAMPLE_COUNT, sampled_texture, upload,
};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCompareFunction, MTLCreateSystemDefaultDevice, MTLDepthStencilDescriptor,
    MTLDepthStencilState, MTLDevice, MTLIndexType, MTLLibrary, MTLLoadAction, MTLPixelFormat,
    MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLStoreAction, MTLTexture,
};

use crate::{
    camera::{Camera, dot, subtract},
    part::{Part, Segment},
};

const DEPTH_FORMAT: MTLPixelFormat = MTLPixelFormat::Depth32Float;

#[derive(Clone)]
pub struct Frame {
    pub part: Arc<Part>,
    pub camera: Camera,
    pub background: [f32; 4],
    pub edge_color: [f32; 4],
    pub selected_face: Option<usize>,
    pub selection_color: [f32; 4],
    /// The grid, the sketches and what is being drawn.
    pub lines: Vec<Lines>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lines {
    pub segments: Vec<Segment>,
    pub color: [f32; 4],
    /// In points of the screen.
    pub width: f32,
    /// Whether the lines show through the part.
    pub on_top: bool,
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.part, &other.part)
            && self.camera == other.camera
            && self.background == other.background
            && self.edge_color == other.edge_color
            && self.selected_face == other.selected_face
            && self.selection_color == other.selection_color
            && self.lines == other.lines
    }
}

/// Matches `View` in `part.metal`.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct View {
    right: [f32; 4],
    up: [f32; 4],
    back: [f32; 4],
    target: [f32; 4],
    size: [f32; 2],
    scale: f32,
    reach: f32,
}

type Buffer = Retained<ProtocolObject<dyn MTLBuffer>>;
type Encoder = ProtocolObject<dyn MTLRenderCommandEncoder>;

/// Draws a [`Part`] with Metal.
pub struct PartRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    faces: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    lines: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    nearest: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
    always: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
    samples: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    depth: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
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
        let device = MTLCreateSystemDefaultDevice().context("this Mac has no Metal device")?;
        let queue = device
            .newCommandQueue()
            .context("could not create a Metal command queue")?;
        let library = device
            .newLibraryWithSource_options_error(
                &NSString::from_str(include_str!("part.metal")),
                None,
            )
            .map_err(|error| anyhow!("could not compile the canvas shaders: {error}"))?;
        let depth_state = |compare, is_kept| {
            let descriptor = MTLDepthStencilDescriptor::new();
            descriptor.setDepthCompareFunction(compare);
            descriptor.setDepthWriteEnabled(is_kept);
            device
                .newDepthStencilStateWithDescriptor(&descriptor)
                .context("could not prepare the depth of the canvas")
        };
        Ok(Self {
            faces: pipeline(&device, &library, "face_vertex", "face_fragment")?,
            lines: pipeline(&device, &library, "line_vertex", "line_fragment")?,
            nearest: depth_state(MTLCompareFunction::LessEqual, true)?,
            always: depth_state(MTLCompareFunction::Always, false)?,
            device,
            queue,
            samples: None,
            depth: None,
            uploaded: None,
        })
    }

    fn device(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.device
    }

    fn draw(
        &mut self,
        frame: &Frame,
        area: CanvasArea,
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>> {
        let samples = sampled_texture(&mut self.samples, &self.device, target, PIXEL_FORMAT)?;
        let depth = sampled_texture(&mut self.depth, &self.device, target, DEPTH_FORMAT)?;
        if !self
            .uploaded
            .as_ref()
            .is_some_and(|uploaded| Arc::ptr_eq(&uploaded.part, &frame.part))
        {
            self.uploaded = Some(UploadedPart {
                vertices: upload(&self.device, &frame.part.vertices)?,
                indices: upload(&self.device, &frame.part.indices)?,
                edges: upload(&self.device, &frame.part.edges)?,
                part: frame.part.clone(),
            });
        }
        let uploaded = self.uploaded.as_ref().context("there is nothing to draw")?;
        let commands = self
            .queue
            .commandBuffer()
            .context("could not create a Metal command buffer")?;

        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: Every pass has a first color attachment.
        let attachment = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        attachment.setTexture(Some(&samples));
        attachment.setResolveTexture(Some(target));
        attachment.setLoadAction(MTLLoadAction::Clear);
        attachment.setStoreAction(MTLStoreAction::MultisampleResolve);
        let [red, green, blue, alpha] = frame.background.map(f64::from);
        attachment.setClearColor(MTLClearColor {
            red,
            green,
            blue,
            alpha,
        });
        let depth_attachment = pass.depthAttachment();
        depth_attachment.setTexture(Some(&depth));
        depth_attachment.setLoadAction(MTLLoadAction::Clear);
        depth_attachment.setStoreAction(MTLStoreAction::DontCare);
        depth_attachment.setClearDepth(1.);
        let encoder = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .context("could not create a Metal encoder")?;

        let view = view_of(frame, area);
        // SAFETY: Metal copies the bytes, and `View` matches its shader type.
        unsafe {
            let bytes = NonNull::from(&view).cast();
            encoder.setVertexBytes_length_atIndex(bytes, mem::size_of::<View>(), 1);
            encoder.setFragmentBytes_length_atIndex(bytes, mem::size_of::<View>(), 1);
        }
        encoder.setDepthStencilState(Some(&self.nearest));
        if let (Some(vertices), Some(indices)) = (&uploaded.vertices, &uploaded.indices) {
            encoder.setRenderPipelineState(&self.faces);
            // SAFETY: The shader reads the vertices that the indices name, and
            // `Part` checked that they exist.
            unsafe { encoder.setVertexBuffer_offset_atIndex(Some(vertices), 0, 0) };
            for body in &frame.part.bodies {
                draw_faces(&encoder, indices, body.indices.clone(), body.color);
            }
            let selected = frame.selected_face;
            if let Some(face) = selected.and_then(|face| frame.part.faces.get(face)) {
                draw_faces(
                    &encoder,
                    indices,
                    face.indices.clone(),
                    frame.selection_color,
                );
            }
        }
        encoder.setRenderPipelineState(&self.lines);
        for lines in &frame.lines {
            encoder.setDepthStencilState(Some(if lines.on_top {
                &self.always
            } else {
                &self.nearest
            }));
            if let Some(segments) = upload(&self.device, &lines.segments)? {
                let width = lines.width * area.scale_factor;
                draw_lines(
                    &encoder,
                    &segments,
                    lines.segments.len(),
                    lines.color,
                    width,
                );
            }
        }
        encoder.setDepthStencilState(Some(&self.nearest));
        if let Some(edges) = &uploaded.edges {
            let count = frame.part.edges.len();
            draw_lines(&encoder, edges, count, frame.edge_color, area.scale_factor);
        }
        encoder.endEncoding();
        Ok(commands)
    }
}

fn view_of(frame: &Frame, area: CanvasArea) -> View {
    let camera = &frame.camera;
    let back = camera.back();
    let depth = |point| dot(subtract(point, camera.target), back).abs();
    let corners = frame.part.extent().map(|extent| extent.corners());
    let lines = frame.lines.iter().flat_map(|lines| &lines.segments);
    let ends = lines.flat_map(|segment| [segment.start, segment.end]);
    let reach = corners
        .into_iter()
        .flatten()
        .chain(ends)
        .map(depth)
        .fold(1., f32::max);
    let extended = |[x, y, z]: [f32; 3]| [x, y, z, 0.];
    View {
        right: extended(camera.right),
        up: extended(camera.up),
        back: extended(back),
        target: extended(camera.target),
        size: area.pixels(),
        scale: camera.scale * area.scale_factor,
        reach: reach * 1.01,
    }
}

fn set_color(encoder: &Encoder, color: [f32; 4]) {
    // SAFETY: Metal copies the bytes, which are the color that the shaders read.
    unsafe {
        encoder.setFragmentBytes_length_atIndex(
            NonNull::from(&color).cast(),
            mem::size_of_val(&color),
            0,
        );
    }
}

fn draw_faces(
    encoder: &Encoder,
    indices: &ProtocolObject<dyn MTLBuffer>,
    range: std::ops::Range<usize>,
    color: [f32; 4],
) {
    if range.is_empty() {
        return;
    }
    set_color(encoder, color);
    // SAFETY: The ranges of a part lie inside its indices.
    unsafe {
        encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset(
            MTLPrimitiveType::Triangle,
            range.len(),
            MTLIndexType::UInt32,
            indices,
            range.start * mem::size_of::<u32>(),
        );
    }
}

fn draw_lines(
    encoder: &Encoder,
    segments: &ProtocolObject<dyn MTLBuffer>,
    count: usize,
    color: [f32; 4],
    width: f32,
) {
    set_color(encoder, color);
    // SAFETY: The buffer holds `count` segments, and Metal copies the width.
    unsafe {
        encoder.setVertexBuffer_offset_atIndex(Some(segments), 0, 0);
        encoder.setVertexBytes_length_atIndex(
            NonNull::from(&width).cast(),
            mem::size_of::<f32>(),
            2,
        );
        encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
            MTLPrimitiveType::TriangleStrip,
            0,
            4,
            count,
        );
    }
}

fn pipeline(
    device: &ProtocolObject<dyn MTLDevice>,
    library: &ProtocolObject<dyn MTLLibrary>,
    vertex: &str,
    fragment: &str,
) -> Result<Retained<ProtocolObject<dyn MTLRenderPipelineState>>> {
    let function = |name: &str| {
        library
            .newFunctionWithName(&NSString::from_str(name))
            .with_context(|| format!("the canvas shaders lack {name}"))
    };
    let descriptor = MTLRenderPipelineDescriptor::new();
    let (vertex, fragment) = (function(vertex)?, function(fragment)?);
    descriptor.setVertexFunction(Some(&vertex));
    descriptor.setFragmentFunction(Some(&fragment));
    descriptor.setRasterSampleCount(SAMPLE_COUNT);
    descriptor.setDepthAttachmentPixelFormat(DEPTH_FORMAT);
    // SAFETY: Every pipeline has a first color attachment.
    let attachment = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    attachment.setPixelFormat(PIXEL_FORMAT);
    attachment.setBlendingEnabled(true);
    attachment.setSourceRGBBlendFactor(MTLBlendFactor::One);
    attachment.setSourceAlphaBlendFactor(MTLBlendFactor::One);
    attachment.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    attachment.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
    device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .map_err(|error| anyhow!("could not prepare the canvas shaders: {error}"))
}

#[cfg(test)]
pub mod tests {
    use gpui::{px, size};
    use objc2_metal::{
        MTLCommandBufferStatus, MTLOrigin, MTLRegion, MTLSize, MTLStorageMode,
        MTLTextureDescriptor, MTLTextureUsage,
    };
    use serde_json::json;

    use super::*;
    use crate::{camera::Plane, part::tests::scene};

    /// The pixels of a frame, as blue, green, red and alpha.
    pub fn picture(frame: &Frame, width: usize, height: usize) -> Vec<[u8; 4]> {
        let mut renderer = PartRenderer::new().unwrap();
        let descriptor = MTLTextureDescriptor::new();
        unsafe {
            descriptor.setWidth(width);
            descriptor.setHeight(height);
        }
        descriptor.setPixelFormat(PIXEL_FORMAT);
        descriptor.setUsage(MTLTextureUsage::RenderTarget);
        descriptor.setStorageMode(MTLStorageMode::Shared);
        let target = renderer
            .device()
            .newTextureWithDescriptor(&descriptor)
            .unwrap();
        let area = CanvasArea {
            size: size(px(width as f32), px(height as f32)),
            scale_factor: 1.,
        };
        let commands = renderer.draw(frame, area, &target).unwrap();
        commands.commit();
        commands.waitUntilCompleted();
        assert_eq!(commands.status(), MTLCommandBufferStatus::Completed);
        let mut pixels = vec![[0; 4]; width * height];
        unsafe {
            target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::from(pixels.as_mut_slice()).cast(),
                width * 4,
                MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width,
                        height,
                        depth: 1,
                    },
                },
                0,
            );
        }
        pixels
    }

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
            selected_face: None,
            selection_color: [0., 1., 0., 1.],
            lines: vec![line(0., false)],
        };
        let at = |pixels: &[[u8; 4]], x: usize, y: usize| pixels[y * 100 + x];
        // The top face spans 50..90 to the right and 10..50 downwards.
        let pixels = picture(&frame, 100, 100);
        let [blue, green, red, _] = at(&pixels, 70, 30);
        assert!(red > 150 && green == 0 && blue == 0);
        assert_eq!(at(&pixels, 20, 40), [255, 0, 0, 255], "the line beside");
        assert_eq!(at(&pixels, 70, 40)[0], 0, "the line under the face");
        assert_eq!(at(&pixels, 20, 80), [0, 0, 0, 255]);
        let [blue, green, red, _] = at(&pixels, 90, 30);
        assert!(blue > 60 && green > 60 && red > 60, "the edge");

        frame.lines = vec![line(0., true)];
        frame.selected_face = Some(0);
        let pixels = picture(&frame, 100, 100);
        assert_eq!(at(&pixels, 70, 40), [255, 0, 0, 255]);
        let [blue, green, red, _] = at(&pixels, 70, 30);
        assert!(green > 150 && red == 0 && blue == 0);
    }
}
