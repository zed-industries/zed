use std::{collections::BTreeSet, mem, ptr::NonNull, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLLoadAction, MTLPrimitiveType,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLStoreAction, MTLTexture,
};

use engineering_workbench::{
    Viewport,
    native_canvas::{
        CanvasArea, CanvasRenderer, PIXEL_FORMAT, SAMPLE_COUNT, sampled_texture, upload,
    },
};
use gpui::SharedString;

use crate::drawing::{Drawing, Layer, Shape};

/// Draws a [`Drawing`] with Metal. Shapes smooth their own edges. The samples
/// smooth the filled polygons.
pub struct DrawingRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    shapes: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    fills: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    samples: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    uploaded: Vec<UploadedDrawing>,
}

struct UploadedDrawing {
    drawing: Arc<Drawing>,
    shapes: Option<Retained<ProtocolObject<dyn MTLBuffer>>>,
    corners: Option<Retained<ProtocolObject<dyn MTLBuffer>>>,
}

/// Matches `Camera` in `canvas.metal`.
#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
struct Camera {
    /// The point at the top left, in millimetres.
    pub origin: [f32; 2],
    /// The size of the target, in pixels.
    pub size: [f32; 2],
    /// Pixels per millimetre.
    pub scale: f32,
    /// Pixels per point of the screen.
    pub point_size: f32,
}

#[derive(Clone)]
pub struct Frame {
    pub drawing: Arc<Drawing>,
    /// Lines over the drawing that show what is not connected.
    pub connections: Option<Arc<Drawing>>,
    /// Drawn over everything else.
    pub highlight: Option<Arc<Drawing>>,
    /// How far the highlight is dragged, in millimetres.
    pub highlight_offset: [f32; 2],
    pub hidden_layers: Arc<BTreeSet<SharedString>>,
    pub viewport: Viewport,
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        let is_same = |one: &Option<Arc<Drawing>>, other: &Option<Arc<Drawing>>| match (one, other)
        {
            (Some(one), Some(other)) => Arc::ptr_eq(one, other),
            (None, None) => true,
            _ => false,
        };
        Arc::ptr_eq(&self.drawing, &other.drawing)
            && is_same(&self.connections, &other.connections)
            && is_same(&self.highlight, &other.highlight)
            && self.highlight_offset == other.highlight_offset
            && self.hidden_layers == other.hidden_layers
            && self.viewport == other.viewport
    }
}

impl CanvasRenderer for DrawingRenderer {
    type Frame = Frame;

    fn new() -> Result<Self> {
        let device = MTLCreateSystemDefaultDevice().context("this Mac has no Metal device")?;
        let queue = device
            .newCommandQueue()
            .context("could not create a Metal command queue")?;
        let library = device
            .newLibraryWithSource_options_error(
                &NSString::from_str(include_str!("canvas.metal")),
                None,
            )
            .map_err(|error| anyhow!("could not compile the canvas shaders: {error}"))?;
        Ok(Self {
            shapes: pipeline(&device, &library, "shape_vertex", "shape_fragment")?,
            fills: pipeline(&device, &library, "fill_vertex", "fill_fragment")?,
            device,
            queue,
            samples: None,
            uploaded: Vec::new(),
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
        let camera = Camera {
            origin: frame.viewport.origin(area.size),
            size: area.pixels(),
            scale: frame.viewport.scale() * area.scale_factor,
            point_size: area.scale_factor,
        };
        let highlight = frame.highlight.as_ref();
        let highlight = highlight.map(|highlight| (highlight, frame.highlight_offset));
        let mut drawings = vec![(&frame.drawing, [0.; 2])];
        drawings.extend(frame.connections.as_ref().map(|lines| (lines, [0.; 2])));
        drawings.extend(highlight);
        let is_visible = |layer: &Layer| {
            let name = layer.name.as_ref();
            name.is_none_or(|name| !frame.hidden_layers.contains(name))
        };
        self.draw_layers(&drawings, is_visible, camera, target)
    }
}

impl DrawingRenderer {
    /// The first drawing gives the background, and the next ones cover it. Each
    /// comes with its offset in millimetres.
    fn draw_layers(
        &mut self,
        drawings: &[(&Arc<Drawing>, [f32; 2])],
        is_visible: impl Fn(&Layer) -> bool,
        camera: Camera,
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>> {
        self.upload(drawings)?;
        let samples = sampled_texture(&mut self.samples, &self.device, target, PIXEL_FORMAT)?;
        let (first, _) = drawings.first().context("there is nothing to draw")?;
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
        let [red, green, blue, alpha] = first.background.map(f64::from);
        attachment.setClearColor(MTLClearColor {
            red,
            green,
            blue,
            alpha,
        });
        let encoder = commands
            .renderCommandEncoderWithDescriptor(&pass)
            .context("could not create a Metal encoder")?;

        let layers = self
            .uploaded
            .iter()
            .zip(drawings)
            .flat_map(|(uploaded, (_, offset))| {
                let layers = uploaded.drawing.layers.iter();
                layers.map(move |layer| (uploaded, layer, offset))
            });
        for (uploaded, layer, offset) in layers {
            if !is_visible(layer) {
                continue;
            }
            let camera = Camera {
                origin: [camera.origin[0] - offset[0], camera.origin[1] - offset[1]],
                ..camera
            };
            // SAFETY: Metal copies the bytes, and `Camera` matches its shader type.
            unsafe {
                encoder.setVertexBytes_length_atIndex(
                    NonNull::from(&camera).cast(),
                    mem::size_of::<Camera>(),
                    1,
                );
            }
            let visible = uploaded.drawing.visible_shapes(layer, camera.scale);
            // SAFETY: The color matches its shader type. The ranges of a layer
            // lie inside the buffers, which hold the whole drawing.
            unsafe {
                encoder.setFragmentBytes_length_atIndex(
                    NonNull::from(&layer.color).cast(),
                    mem::size_of_val(&layer.color),
                    0,
                );
                if !layer.corners.is_empty() {
                    encoder.setRenderPipelineState(&self.fills);
                    encoder.setVertexBuffer_offset_atIndex(uploaded.corners.as_deref(), 0, 0);
                    encoder.drawPrimitives_vertexStart_vertexCount(
                        MTLPrimitiveType::Triangle,
                        layer.corners.start,
                        layer.corners.len(),
                    );
                }
                if !visible.is_empty() {
                    encoder.setRenderPipelineState(&self.shapes);
                    encoder.setVertexBuffer_offset_atIndex(
                        uploaded.shapes.as_deref(),
                        visible.start * mem::size_of::<Shape>(),
                        0,
                    );
                    encoder.drawPrimitives_vertexStart_vertexCount_instanceCount(
                        MTLPrimitiveType::TriangleStrip,
                        0,
                        4,
                        visible.len(),
                    );
                }
            }
        }
        encoder.endEncoding();
        Ok(commands)
    }

    fn upload(&mut self, drawings: &[(&Arc<Drawing>, [f32; 2])]) -> Result<()> {
        let mut previous = mem::take(&mut self.uploaded);
        for &(drawing, _) in drawings {
            let existing = previous
                .iter()
                .position(|uploaded| Arc::ptr_eq(&uploaded.drawing, drawing));
            let uploaded = match existing {
                Some(index) => previous.swap_remove(index),
                None => UploadedDrawing {
                    shapes: upload(&self.device, &drawing.shapes)?,
                    corners: upload(&self.device, &drawing.corners)?,
                    drawing: drawing.clone(),
                },
            };
            self.uploaded.push(uploaded);
        }
        Ok(())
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
mod tests {
    use objc2_metal::{
        MTLCommandBufferStatus, MTLOrigin, MTLRegion, MTLSize, MTLStorageMode,
        MTLTextureDescriptor, MTLTextureUsage,
    };
    use serde_json::json;

    use super::*;

    const SIDE: usize = 100;

    fn picture(shapes: serde_json::Value) -> Vec<[u8; 4]> {
        picture_of(&[(&drawing(shapes), [0.; 2])], |_| true)
    }

    fn drawing(shapes: serde_json::Value) -> Arc<Drawing> {
        let scene = json!({
            "units_per_mm": 1.0,
            "background": [0.0, 0.0, 0.0, 1.0],
            "layers": [
                { "color": [0.0, 0.0, 1.0, 1.0] },
                { "color": [1.0, 0.0, 0.0, 1.0], "board_layer": "F.Cu" },
            ],
            "items": [{ "id": null, "shapes": shapes }],
        });
        Arc::new(serde_json::from_str(&scene.to_string()).unwrap())
    }

    fn picture_of(
        drawings: &[(&Arc<Drawing>, [f32; 2])],
        is_visible: impl Fn(&Layer) -> bool,
    ) -> Vec<[u8; 4]> {
        let mut renderer = DrawingRenderer::new().unwrap();
        let descriptor = MTLTextureDescriptor::new();
        unsafe {
            descriptor.setWidth(SIDE);
            descriptor.setHeight(SIDE);
        }
        descriptor.setPixelFormat(PIXEL_FORMAT);
        descriptor.setUsage(MTLTextureUsage::RenderTarget);
        descriptor.setStorageMode(MTLStorageMode::Shared);
        let target = renderer
            .device()
            .newTextureWithDescriptor(&descriptor)
            .unwrap();
        let camera = Camera {
            origin: [0.; 2],
            size: [SIDE as f32; 2],
            scale: 10.,
            point_size: 1.,
        };
        let commands = renderer
            .draw_layers(drawings, is_visible, camera, &target)
            .unwrap();
        commands.commit();
        commands.waitUntilCompleted();
        assert_eq!(commands.status(), MTLCommandBufferStatus::Completed);
        let mut pixels = vec![[0; 4]; SIDE * SIDE];
        unsafe {
            target.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::from(pixels.as_mut_slice()).cast(),
                SIDE * 4,
                MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width: SIDE,
                        height: SIDE,
                        depth: 1,
                    },
                },
                0,
            );
        }
        pixels
    }

    const BLACK: [u8; 4] = [0, 0, 0, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const RED: [u8; 4] = [0, 0, 255, 255];

    #[test]
    fn test_draws_each_kind_of_shape() {
        let pixels = picture(json!([
            [0, 0.0, "line", 1, 1, 4, 1, 0.5],
            [0, 0.0, "disc", 7, 2, 1],
            [0, 0.0, "ring", 2, 5, 1, 0.4],
            [0, 0.0, "rect", 5, 5, 2, 1, 0, 0.0],
            [0, 0.0, "polygon", [[7, 4, 9, 4, 9, 6, 7, 6]]],
            // From the right, through the bottom, to the left.
            [0, 0.0, "arc", 5, 8, 1, 6, 8, 4, 8, 0.4],
            [0, 0.0, "cross", 1.05, 8.05],
        ]));
        let at = |x: usize, y: usize| pixels[y * SIDE + x];
        for (x, y) in [
            (25, 10),
            (70, 20),
            (30, 50),
            (58, 50),
            (80, 50),
            (50, 90),
            (14, 80),
        ] {
            assert_eq!(at(x, y), BLUE, "at {x}, {y}");
        }
        for (x, y) in [
            (25, 15),
            (85, 20),
            (20, 50),
            (50, 58),
            (95, 50),
            (50, 70),
            (13, 83),
        ] {
            assert_eq!(at(x, y), BLACK, "at {x}, {y}");
        }
    }

    #[test]
    fn test_upper_layers_cover_lower_ones() {
        let pixels = picture(json!([
            [1, 0.0, "disc", 5, 5, 1],
            [0, 0.0, "polygon", [[0, 0, 10, 0, 10, 10, 0, 10]]],
        ]));
        assert_eq!(pixels[50 * SIDE + 50], RED);
        assert_eq!(pixels[10 * SIDE + 10], BLUE);
    }

    #[test]
    fn test_a_second_drawing_covers_the_first_and_layers_can_be_hidden() {
        let below = drawing(json!([[1, 0.0, "disc", 5, 5, 4]]));
        let above = drawing(json!([[0, 0.0, "disc", 5, 5, 1]]));
        let center = 50 * SIDE + 50;
        let pixels = picture_of(&[(&below, [0.; 2]), (&above, [0.; 2])], |_| true);
        assert_eq!((pixels[center], pixels[center + 20]), (BLUE, RED));
        let pixels = picture_of(&[(&below, [0.; 2]), (&above, [2., 0.])], |_| true);
        assert_eq!((pixels[center], pixels[center + 20]), (RED, BLUE));
        let pixels = picture_of(&[(&below, [0.; 2]), (&above, [0.; 2])], |layer| {
            layer.name.is_none()
        });
        assert_eq!((pixels[center], pixels[center + 20]), (BLUE, BLACK));
    }
}
