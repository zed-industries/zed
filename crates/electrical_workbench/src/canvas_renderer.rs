use std::{collections::BTreeSet, mem, ptr::NonNull, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBlendFactor, MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLLoadAction, MTLOrigin, MTLPixelFormat,
    MTLPrimitiveType, MTLRegion, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLSize, MTLStoreAction, MTLTexture,
    MTLTextureDescriptor,
};

use engineering_workbench::{
    Viewport,
    native_canvas::{
        CanvasArea, CanvasRenderer, PIXEL_FORMAT, SAMPLE_COUNT, sampled_texture, upload,
    },
};
use gpui::SharedString;

use crate::{
    board_heat::{HEAT_COLORS, HeatPicture},
    drawing::{Drawing, Layer, Shape},
};

/// Draws a [`Drawing`] with Metal. Shapes smooth their own edges. The samples
/// smooth the filled polygons.
pub struct DrawingRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    shapes: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    fills: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    heat_shapes: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    heat_fills: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    heat: Option<UploadedHeat>,
    samples: Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    uploaded: Vec<UploadedDrawing>,
}

struct UploadedHeat {
    picture: Arc<HeatPicture>,
    texture: Retained<ProtocolObject<dyn MTLTexture>>,
}

/// How the shapes of a layer get their color.
#[derive(Clone, Copy)]
enum Paint {
    Color([f32; 4]),
    /// From the temperature at each place, times a brightness.
    Heat(f32),
}

/// Matches `HeatPlace` in `canvas.metal`.
#[repr(C, align(8))]
struct HeatPlace {
    origin: [f32; 2],
    size: [f32; 2],
    brightness: f32,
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
    /// The temperatures of the board, in place of the usual colors.
    pub heat: Option<Arc<HeatPicture>>,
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
        fn is_same<T>(one: &Option<Arc<T>>, other: &Option<Arc<T>>) -> bool {
            match (one, other) {
                (Some(one), Some(other)) => Arc::ptr_eq(one, other),
                (None, None) => true,
                _ => false,
            }
        }
        Arc::ptr_eq(&self.drawing, &other.drawing)
            && is_same(&self.heat, &other.heat)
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
            heat_shapes: pipeline(&device, &library, "shape_vertex", "heat_shape_fragment")?,
            heat_fills: pipeline(&device, &library, "fill_vertex", "heat_fill_fragment")?,
            heat: None,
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
        let heat = frame.heat.as_ref();
        let paint = |index: usize, layer: &Layer| {
            let name = layer.name.as_ref();
            if name.is_some_and(|name| frame.hidden_layers.contains(name)) {
                return None;
            }
            match heat {
                Some(heat) if index == 0 => paint_on_heat(layer, heat),
                _ => Some(Paint::Color(layer.color)),
            }
        };
        self.draw_layers(&drawings, paint, heat, camera, target)
    }
}

impl DrawingRenderer {
    /// The first drawing gives the background, and the next ones cover it. Each
    /// comes with its offset in millimetres.
    fn draw_layers(
        &mut self,
        drawings: &[(&Arc<Drawing>, [f32; 2])],
        paint: impl Fn(usize, &Layer) -> Option<Paint>,
        heat: Option<&Arc<HeatPicture>>,
        camera: Camera,
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>> {
        self.upload(drawings)?;
        self.upload_heat(heat)?;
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

        let mut layers = Vec::new();
        for (index, (uploaded, (_, offset))) in self.uploaded.iter().zip(drawings).enumerate() {
            for layer in &uploaded.drawing.layers {
                if let Some(paint) = paint(index, layer) {
                    layers.push((uploaded, layer, offset, paint));
                }
            }
        }
        if let Some(heat) = &self.heat {
            // The map lies below everything else of the board.
            layers.sort_by_key(|(_, layer, ..)| !layer.is_board_area);
            // SAFETY: Metal copies the bytes, and the colors match their shader type.
            unsafe {
                encoder.setFragmentTexture_atIndex(Some(&heat.texture), 0);
                encoder.setFragmentBytes_length_atIndex(
                    NonNull::from(&HEAT_COLORS).cast(),
                    mem::size_of_val(&HEAT_COLORS),
                    2,
                );
            }
        }
        for (uploaded, layer, offset, paint) in layers {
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
            let (fills, shapes) = match (paint, &self.heat) {
                (Paint::Heat(brightness), Some(UploadedHeat { picture, .. })) => {
                    let place = HeatPlace {
                        origin: picture.origin,
                        size: picture.size,
                        brightness,
                    };
                    // SAFETY: Metal copies the bytes, and both match their shader types.
                    unsafe {
                        encoder.setFragmentBytes_length_atIndex(
                            NonNull::from(&place).cast(),
                            mem::size_of::<HeatPlace>(),
                            0,
                        );
                        encoder.setFragmentBytes_length_atIndex(
                            NonNull::from(&camera).cast(),
                            mem::size_of::<Camera>(),
                            1,
                        );
                    }
                    (&self.heat_fills, &self.heat_shapes)
                }
                (Paint::Heat(_), None) => continue,
                (Paint::Color(color), _) => {
                    // SAFETY: Metal copies the bytes, and the color matches its shader type.
                    unsafe {
                        encoder.setFragmentBytes_length_atIndex(
                            NonNull::from(&color).cast(),
                            mem::size_of_val(&color),
                            0,
                        );
                    }
                    (&self.fills, &self.shapes)
                }
            };
            // SAFETY: The ranges of a layer lie inside the buffers, which hold
            // the whole drawing.
            unsafe {
                if !layer.corners.is_empty() {
                    encoder.setRenderPipelineState(fills);
                    encoder.setVertexBuffer_offset_atIndex(uploaded.corners.as_deref(), 0, 0);
                    encoder.drawPrimitives_vertexStart_vertexCount(
                        MTLPrimitiveType::Triangle,
                        layer.corners.start,
                        layer.corners.len(),
                    );
                }
                if !visible.is_empty() {
                    encoder.setRenderPipelineState(shapes);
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

    fn upload_heat(&mut self, picture: Option<&Arc<HeatPicture>>) -> Result<()> {
        let Some(picture) = picture else {
            self.heat = None;
            return Ok(());
        };
        let is_uploaded = |heat: &UploadedHeat| Arc::ptr_eq(&heat.picture, picture);
        if self.heat.as_ref().is_some_and(is_uploaded) {
            return Ok(());
        }
        let (width, height) = (picture.columns, picture.rows);
        anyhow::ensure!(
            width > 0 && height > 0 && picture.values.len() == width * height,
            "the heat map does not have its size"
        );
        let values: Vec<u16> = picture
            .values
            .iter()
            .map(|value| (value.clamp(0., 1.) * f32::from(u16::MAX)).round() as u16)
            .collect();
        let descriptor = MTLTextureDescriptor::new();
        // SAFETY: Neither side is zero, and a map has far fewer cells than the
        // largest texture.
        unsafe {
            descriptor.setWidth(width);
            descriptor.setHeight(height);
        }
        descriptor.setPixelFormat(MTLPixelFormat::R16Unorm);
        let texture = self
            .device
            .newTextureWithDescriptor(&descriptor)
            .context("could not create the texture of the heat map")?;
        // SAFETY: The region is the whole texture, and there is a value for
        // each of its pixels.
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                MTLRegion {
                    origin: MTLOrigin { x: 0, y: 0, z: 0 },
                    size: MTLSize {
                        width,
                        height,
                        depth: 1,
                    },
                },
                0,
                NonNull::from(values.as_slice()).cast(),
                width * mem::size_of::<u16>(),
            );
        }
        self.heat = Some(UploadedHeat {
            picture: picture.clone(),
            texture,
        });
        Ok(())
    }
}

/// Over a heat map, the board is drawn in dark lines. Only the copper layer of
/// the map is shown, and what is printed on its side.
fn paint_on_heat(layer: &Layer, heat: &HeatPicture) -> Option<Paint> {
    if layer.is_board_area {
        return Some(Paint::Heat(1.));
    }
    let name = layer.name.as_deref()?;
    if name == heat.layer.as_ref() {
        return (!layer.is_text).then_some(Paint::Heat(0.86));
    }
    let side = if &*heat.layer == "B.Cu" { "B." } else { "F." };
    let darkness = match name.strip_prefix(side) {
        Some("SilkS" | "Silkscreen") => 0.8,
        Some("Fab") if !layer.is_text => 0.4,
        _ if name == "Edge.Cuts" => 1.,
        _ => return None,
    };
    Some(Paint::Color([0., 0., 0., darkness]))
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
    use objc2_metal::{MTLCommandBufferStatus, MTLStorageMode, MTLTextureUsage};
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
        let paint = |_, layer: &Layer| is_visible(layer).then_some(Paint::Color(layer.color));
        painted(drawings, paint, None)
    }

    fn painted(
        drawings: &[(&Arc<Drawing>, [f32; 2])],
        paint: impl Fn(usize, &Layer) -> Option<Paint>,
        heat: Option<&Arc<HeatPicture>>,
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
            .draw_layers(drawings, paint, heat, camera, &target)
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

    #[test]
    fn test_a_heat_map_lies_below_the_copper_of_its_layer() {
        let scene = json!({
            "units_per_mm": 1.0,
            "background": [0.0, 0.0, 0.0, 1.0],
            "layers": [
                { "color": [1.0, 1.0, 1.0, 1.0], "board_layer": "B.Cu" },
                { "color": [1.0, 1.0, 1.0, 1.0], "board_layer": "F.Cu" },
                { "color": [1.0, 1.0, 1.0, 1.0], "view_layer": 305 },
            ],
            "items": [{ "id": null, "shapes": [
                [2, 0.0, "polygon", [[1, 1, 9, 1, 9, 9, 1, 9]]],
                [0, 0.0, "disc", 5, 3, 1],
                [1, 0.0, "disc", 2, 5, 0.5],
            ] }],
        });
        let drawing: Arc<Drawing> = Arc::new(serde_json::from_str(&scene.to_string()).unwrap());
        let heat = Arc::new(HeatPicture {
            columns: 2,
            rows: 1,
            origin: [1., 1.],
            size: [8., 8.],
            values: vec![0., 1.],
            layer: "F.Cu".into(),
        });
        let paint = |_, layer: &Layer| paint_on_heat(layer, &heat);
        let pixels = painted(&[(&drawing, [0.; 2])], paint, Some(&heat));
        let at = |x: usize, y: usize| pixels[y * SIDE + x];
        let color = |index: usize, brightness: f32| {
            let [red, green, blue, _] = HEAT_COLORS[index];
            [blue, green, red].map(|part| (part * brightness * 255.).round() as i32)
        };
        let is_near = |pixel: [u8; 4], wanted: [i32; 3]| {
            let mut parts = pixel.iter().zip(wanted);
            parts.all(|(part, wanted)| (i32::from(*part) - wanted).abs() <= 8)
        };
        assert_eq!(at(5, 5), BLACK);
        assert!(is_near(at(20, 20), color(0, 1.)), "{:?}", at(20, 20));
        assert!(is_near(at(80, 20), color(6, 1.)), "{:?}", at(80, 20));
        assert!(is_near(at(50, 70), color(3, 1.)), "{:?}", at(50, 70));
        assert!(is_near(at(20, 50), color(0, 0.86)), "{:?}", at(20, 50));
        // The other side of the board is not shown.
        assert!(is_near(at(50, 30), color(3, 1.)), "{:?}", at(50, 30));
    }
}
