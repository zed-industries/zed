use std::{collections::VecDeque, mem, ptr::NonNull};

use anyhow::{Context as _, Result, bail};
use gpui::{AnyWindowHandle, App, Context, NativeView, Pixels, SharedString, Size, Window};
use objc2::{
    MainThreadMarker, MainThreadOnly as _,
    rc::{Retained, autoreleasepool},
    runtime::ProtocolObject,
};
use objc2_app_kit::NSView;
use objc2_core_foundation::{CGRect, CGSize};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLDevice, MTLPixelFormat,
    MTLResourceOptions, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage,
};
use objc2_quartz_core::{CAMetalDrawable as _, CAMetalLayer};

pub const PIXEL_FORMAT: MTLPixelFormat = MTLPixelFormat::BGRA8Unorm;
pub const SAMPLE_COUNT: usize = 4;
/// More frames than this would only make the canvas trail behind the hand.
const MOST_FRAMES_IN_FLIGHT: usize = 2;

/// Draws the frames of one kind of canvas with Metal.
///
/// GPUI rebuilds all it draws on every frame, which is too slow for designs.
/// Here the shapes stay on the graphics card, and a frame moves the camera.
pub trait CanvasRenderer: Sized {
    type Frame: PartialEq;

    fn new() -> Result<Self>;

    fn device(&self) -> &ProtocolObject<dyn MTLDevice>;

    /// Encodes a frame into a new command buffer, for the caller to commit.
    fn draw(
        &mut self,
        frame: &Self::Frame,
        area: CanvasArea,
        target: &ProtocolObject<dyn MTLTexture>,
    ) -> Result<Retained<ProtocolObject<dyn MTLCommandBuffer>>>;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasArea {
    pub size: Size<Pixels>,
    /// Pixels per point of the screen.
    pub scale_factor: f32,
}

impl CanvasArea {
    pub fn pixels(&self) -> [f32; 2] {
        [self.size.width, self.size.height].map(|side| (side.as_f32() * self.scale_factor).round())
    }
}

/// A Metal view that shows a design beneath the interface of its window.
pub struct NativeCanvas<R: CanvasRenderer> {
    surface: Option<Result<Surface<R>, SharedString>>,
}

struct Surface<R: CanvasRenderer> {
    view: NativeView,
    window: AnyWindowHandle,
    layer: Retained<CAMetalLayer>,
    renderer: R,
    frames: VecDeque<Retained<ProtocolObject<dyn MTLCommandBuffer>>>,
    shown: Option<(R::Frame, CanvasArea)>,
}

impl<R: CanvasRenderer> Default for NativeCanvas<R> {
    fn default() -> Self {
        Self { surface: None }
    }
}

impl<R: CanvasRenderer> NativeCanvas<R> {
    /// The element that shows the canvas.
    pub fn view(&mut self, window: &mut Window, cx: &mut App) -> Result<NativeView, SharedString> {
        // A native view cannot follow its tab into another window.
        if let Some(Ok(surface)) = &self.surface
            && surface.window != window.window_handle()
        {
            self.surface = None;
        }
        self.surface
            .get_or_insert_with(|| {
                Surface::new(window, cx).map_err(|error| {
                    log::error!("could not create a canvas: {error:#}");
                    format!("{error:#}").into()
                })
            })
            .as_ref()
            .map(|surface| surface.view.clone())
            .map_err(Clone::clone)
    }

    /// Shows a frame, or asks the view to try again when the graphics card is
    /// still busy with earlier ones.
    pub fn show<V: 'static>(
        &mut self,
        frame: R::Frame,
        size: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        let Some(Ok(surface)) = &mut self.surface else {
            return;
        };
        let area = CanvasArea {
            size,
            scale_factor: window.scale_factor(),
        };
        match surface.show(frame, area) {
            Ok(true) => {}
            Ok(false) => {
                let view = cx.weak_entity();
                window.on_next_frame(move |_, cx| {
                    if let Err(error) = view.update(cx, |_, cx| cx.notify()) {
                        log::debug!("the design closed before its next frame: {error}");
                    }
                });
            }
            Err(error) => {
                log::error!("{error:#}");
                self.surface = Some(Err(format!("{error:#}").into()));
                cx.notify();
            }
        }
    }
}

impl<R: CanvasRenderer> Surface<R> {
    fn new(window: &mut Window, cx: &mut App) -> Result<Self> {
        let renderer = R::new()?;
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(renderer.device()));
        layer.setPixelFormat(PIXEL_FORMAT);
        // SAFETY: The name is a constant of the system.
        let color_space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
        layer.setColorspace(color_space.as_deref());

        let main_thread = MainThreadMarker::new().context("not on the main thread")?;
        let view = NSView::initWithFrame(NSView::alloc(main_thread), CGRect::ZERO);
        view.setLayer(Some(&layer));
        view.setWantsLayer(true);
        // SAFETY: This is a new `NSView` that is in no other view.
        let view = unsafe { NativeView::new(NonNull::from(&*view).cast(), window, cx)? };
        Ok(Self {
            view,
            window: window.window_handle(),
            layer,
            renderer,
            frames: VecDeque::new(),
            shown: None,
        })
    }

    /// Returns whether the frame is on its way to the screen, or `false` when
    /// the graphics card is still busy.
    fn show(&mut self, frame: R::Frame, area: CanvasArea) -> Result<bool> {
        let next = (frame, area);
        if self.shown.as_ref() == Some(&next) {
            return Ok(true);
        }
        self.retire_frames()?;
        if self.frames.len() >= MOST_FRAMES_IN_FLIGHT {
            return Ok(false);
        }
        let [width, height] = area.pixels();
        if width < 1. || height < 1. {
            return Ok(true);
        }
        self.layer.setContentsScale(f64::from(area.scale_factor));
        self.layer.setDrawableSize(CGSize {
            width: f64::from(width),
            height: f64::from(height),
        });
        autoreleasepool(|_| {
            let Some(drawable) = self.layer.nextDrawable() else {
                return Ok(false);
            };
            let commands = self.renderer.draw(&next.0, area, &drawable.texture())?;
            commands.presentDrawable(ProtocolObject::from_ref(&*drawable));
            commands.commit();
            self.frames.push_back(commands);
            self.shown = Some(next);
            Ok(true)
        })
    }

    fn retire_frames(&mut self) -> Result<()> {
        while let Some(commands) = self.frames.front() {
            match commands.status() {
                MTLCommandBufferStatus::Completed => {
                    let seconds = commands.GPUEndTime() - commands.GPUStartTime();
                    log::trace!("a canvas frame took {:.1} ms", seconds * 1000.);
                }
                MTLCommandBufferStatus::Error => {
                    let error = commands.error();
                    self.frames.clear();
                    match error {
                        Some(error) => bail!("the canvas could not be drawn: {error}"),
                        None => bail!("the canvas could not be drawn"),
                    }
                }
                _ => break,
            }
            self.frames.pop_front();
        }
        Ok(())
    }
}

/// Copies a slice to the graphics card. Nothing is needed for an empty one.
pub fn upload<T: Copy>(
    device: &ProtocolObject<dyn MTLDevice>,
    content: &[T],
) -> Result<Option<Retained<ProtocolObject<dyn MTLBuffer>>>> {
    if content.is_empty() {
        return Ok(None);
    }
    // SAFETY: Metal copies exactly the bytes of this slice.
    let buffer = unsafe {
        device.newBufferWithBytes_length_options(
            NonNull::from(content).cast(),
            mem::size_of_val(content),
            MTLResourceOptions::StorageModeShared,
        )
    };
    buffer
        .context("the graphics card has no room for this design")
        .map(Some)
}

/// A texture of the size of the target that several samples per pixel go to.
/// Reuses the previous one while the size stays the same.
pub fn sampled_texture(
    previous: &mut Option<Retained<ProtocolObject<dyn MTLTexture>>>,
    device: &ProtocolObject<dyn MTLDevice>,
    target: &ProtocolObject<dyn MTLTexture>,
    format: MTLPixelFormat,
) -> Result<Retained<ProtocolObject<dyn MTLTexture>>> {
    if let Some(texture) = previous
        && texture.width() == target.width()
        && texture.height() == target.height()
    {
        return Ok(texture.clone());
    }
    let descriptor = MTLTextureDescriptor::new();
    // SAFETY: The size is that of an existing texture.
    unsafe {
        descriptor.setTextureType(MTLTextureType::Type2DMultisample);
        descriptor.setSampleCount(SAMPLE_COUNT);
        descriptor.setWidth(target.width());
        descriptor.setHeight(target.height());
    }
    descriptor.setPixelFormat(format);
    descriptor.setUsage(MTLTextureUsage::RenderTarget);
    descriptor.setStorageMode(MTLStorageMode::Private);
    let texture = device
        .newTextureWithDescriptor(&descriptor)
        .context("the graphics card has no room for the canvas")?;
    *previous = Some(texture.clone());
    Ok(texture)
}

/// The pixels of a frame, as blue, green, red and alpha.
#[cfg(any(test, feature = "test-support"))]
pub fn picture<R: CanvasRenderer>(
    frame: &R::Frame,
    width: usize,
    height: usize,
) -> Result<Vec<[u8; 4]>> {
    use gpui::{px, size};
    use objc2_metal::{MTLOrigin, MTLRegion, MTLSize};

    let mut renderer = R::new()?;
    let descriptor = MTLTextureDescriptor::new();
    // SAFETY: Tests ask for pictures that are not empty.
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
        .context("there is no room for the picture")?;
    let area = CanvasArea {
        size: size(px(width as f32), px(height as f32)),
        scale_factor: 1.,
    };
    let commands = renderer.draw(frame, area, &target)?;
    commands.commit();
    commands.waitUntilCompleted();
    anyhow::ensure!(commands.status() == MTLCommandBufferStatus::Completed);
    let mut pixels = vec![[0; 4]; width * height];
    // SAFETY: There is one pixel for each of the region.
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
    Ok(pixels)
}
