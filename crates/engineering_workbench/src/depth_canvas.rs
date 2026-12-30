//! Draws shapes that can hide each other, for canvases with three dimensions.

use std::{mem, ops::Range, ptr::NonNull};

use anyhow::{Context as _, Result, anyhow};
use gpui::{Hsla, Rgba};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandQueue,
    MTLCompareFunction, MTLCreateSystemDefaultDevice, MTLDepthStencilDescriptor,
    MTLDepthStencilState, MTLDevice, MTLIndexType, MTLLibrary, MTLLoadAction, MTLPixelFormat,
    MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLStoreAction, MTLTexture,
};

use crate::{
    camera::{Camera, Placement, Segment, Vector, dot, subtract},
    native_canvas::{CanvasArea, PIXEL_FORMAT, SAMPLE_COUNT, sampled_texture, upload},
};

const DEPTH_FORMAT: MTLPixelFormat = MTLPixelFormat::Depth32Float;

pub type Encoder = ProtocolObject<dyn MTLRenderCommandEncoder>;
pub type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;
type Texture = Retained<ProtocolObject<dyn MTLTexture>>;

pub fn color(color: Hsla) -> [f32; 4] {
    let Rgba { r, g, b, a } = color.into();
    [r, g, b, a]
}

#[derive(Clone, Debug, PartialEq)]
pub struct Lines {
    pub segments: Vec<Segment>,
    pub color: [f32; 4],
    /// In points of the screen.
    pub width: f32,
    /// Whether the lines show through the faces.
    pub on_top: bool,
}

/// Matches `View` in `depth_canvas.metal`.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct View {
    right: [f32; 4],
    up: [f32; 4],
    back: [f32; 4],
    target: [f32; 4],
    size: [f32; 2],
    scale: f32,
    pub reach: f32,
}

impl View {
    /// `points` are the farthest that can be seen.
    pub fn new(
        camera: &Camera,
        points: impl IntoIterator<Item = Vector>,
        area: CanvasArea,
    ) -> Self {
        let back = camera.back();
        let depth = |point| dot(subtract(point, camera.target), back).abs();
        let reach = points.into_iter().map(depth).fold(1., f32::max);
        let extended = |[x, y, z]: Vector| [x, y, z, 0.];
        Self {
            right: extended(camera.right),
            up: extended(camera.up),
            back: extended(back),
            target: extended(camera.target),
            size: area.pixels(),
            scale: camera.scale * area.scale_factor,
            reach: reach * 1.01,
        }
    }

    /// The view in which shapes look as if they were placed somewhere else. The
    /// placement must not size them.
    pub fn placed(&self, placement: &Placement) -> Self {
        let back = placement.inverse();
        let seen = |[x, y, z, _]: [f32; 4]| [x, y, z];
        let direction = |side| {
            let [x, y, z] = back.direction(seen(side));
            [x, y, z, 0.]
        };
        let [x, y, z] = back.point(seen(self.target));
        Self {
            right: direction(self.right),
            up: direction(self.up),
            back: direction(self.back),
            target: [x, y, z, 0.],
            ..*self
        }
    }

    pub fn show(&self, encoder: &Encoder) {
        // SAFETY: Metal copies the bytes, and `View` matches its shader type.
        unsafe {
            let bytes = NonNull::from(self).cast();
            encoder.setVertexBytes_length_atIndex(bytes, mem::size_of::<Self>(), 1);
            encoder.setFragmentBytes_length_atIndex(bytes, mem::size_of::<Self>(), 1);
        }
    }
}

/// What every renderer with depth needs of Metal.
pub struct DepthCanvas {
    pub device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    library: Retained<ProtocolObject<dyn MTLLibrary>>,
    pub faces: Pipeline,
    lines: Pipeline,
    nearest: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
    always: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
    behind_nothing: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
    samples: Option<Texture>,
    depth: Option<Texture>,
}

impl DepthCanvas {
    /// `shaders` come on top of those for faces and lines, and can use them.
    pub fn new(shaders: &str) -> Result<Self> {
        let device = MTLCreateSystemDefaultDevice().context("this Mac has no Metal device")?;
        let queue = device
            .newCommandQueue()
            .context("could not create a Metal command queue")?;
        let source = [include_str!("depth_canvas.metal"), shaders].concat();
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(&source), None)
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
            behind_nothing: depth_state(MTLCompareFunction::LessEqual, false)?,
            library,
            device,
            queue,
            samples: None,
            depth: None,
        })
    }

    pub fn pipeline(&self, vertex: &str, fragment: &str) -> Result<Pipeline> {
        pipeline(&self.device, &self.library, vertex, fragment)
    }

    /// Starts a picture. The nearest shape wins until something else is set.
    pub fn begin(
        &mut self,
        target: &ProtocolObject<dyn MTLTexture>,
        background: [f32; 4],
    ) -> Result<(
        Retained<ProtocolObject<dyn MTLCommandBuffer>>,
        Retained<Encoder>,
    )> {
        let samples = sampled_texture(&mut self.samples, &self.device, target, PIXEL_FORMAT)?;
        let depth = sampled_texture(&mut self.depth, &self.device, target, DEPTH_FORMAT)?;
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
        let [red, green, blue, alpha] = background.map(f64::from);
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
        encoder.setDepthStencilState(Some(&self.nearest));
        Ok((commands, encoder))
    }

    /// What follows until the picture ends is see-through: it hides nothing, and
    /// shows where it touches faces that are there already.
    pub fn begin_overlay(&self, encoder: &Encoder) {
        encoder.setRenderPipelineState(&self.faces);
        encoder.setDepthStencilState(Some(&self.behind_nothing));
        encoder.setDepthBias_slopeScale_clamp(-200., -1., 0.);
    }

    /// What follows lies on the faces that it touches. Only what hides other
    /// shapes keeps its depth.
    pub fn begin_image(&self, encoder: &Encoder, hides: bool) {
        let state = if hides {
            &self.nearest
        } else {
            &self.behind_nothing
        };
        encoder.setDepthStencilState(Some(state));
        encoder.setDepthBias_slopeScale_clamp(-200., -1., 0.);
    }

    pub fn end_image(&self, encoder: &Encoder) {
        encoder.setDepthStencilState(Some(&self.nearest));
        encoder.setDepthBias_slopeScale_clamp(0., 0., 0.);
    }

    pub fn draw_lines(&self, encoder: &Encoder, lines: &Lines, area: CanvasArea) -> Result<()> {
        let Some(segments) = upload(&self.device, &lines.segments)? else {
            return Ok(());
        };
        if lines.on_top {
            encoder.setDepthStencilState(Some(&self.always));
        }
        let width = lines.width * area.scale_factor;
        let all = 0..lines.segments.len();
        self.draw_segments(encoder, &segments, all, lines.color, width);
        encoder.setDepthStencilState(Some(&self.nearest));
        Ok(())
    }

    /// Draws lines that are on the graphics card already. The width is in
    /// pixels.
    pub fn draw_segments(
        &self,
        encoder: &Encoder,
        segments: &ProtocolObject<dyn MTLBuffer>,
        range: Range<usize>,
        color: [f32; 4],
        width: f32,
    ) {
        if range.is_empty() {
            return;
        }
        encoder.setRenderPipelineState(&self.lines);
        set_color(encoder, color);
        let offset = range.start * mem::size_of::<Segment>();
        // SAFETY: Callers name a range that lies inside the segments, and Metal
        // copies the width.
        unsafe {
            encoder.setVertexBuffer_offset_atIndex(Some(segments), offset, 0);
            encoder.setVertexBytes_length_atIndex(
                NonNull::from(&width).cast(),
                mem::size_of::<f32>(),
                2,
            );
            encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                MTLPrimitiveType::TriangleStrip,
                0,
                4,
                range.len(),
            );
        }
    }
}

pub fn set_color(encoder: &Encoder, color: [f32; 4]) {
    // SAFETY: Metal copies the bytes, which are the color that the shaders read.
    unsafe {
        encoder.setFragmentBytes_length_atIndex(
            NonNull::from(&color).cast(),
            mem::size_of_val(&color),
            0,
        );
    }
}

/// Draws a part of the faces, whose vertices are set already.
pub fn draw_faces(
    encoder: &Encoder,
    indices: &ProtocolObject<dyn MTLBuffer>,
    range: Range<usize>,
    color: [f32; 4],
) {
    if range.is_empty() {
        return;
    }
    set_color(encoder, color);
    // SAFETY: Callers name a range that lies inside the indices.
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
