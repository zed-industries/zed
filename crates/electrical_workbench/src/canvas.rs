use std::{
    collections::{BTreeSet, VecDeque},
    ptr::NonNull,
    sync::Arc,
};

use anyhow::{Context as _, Result, bail};
use gpui::{AnyWindowHandle, App, NativeView, Pixels, SharedString, Size, Window};
use objc2::{
    MainThreadMarker, MainThreadOnly as _, rc::Retained, rc::autoreleasepool,
    runtime::ProtocolObject,
};
use objc2_app_kit::NSView;
use objc2_core_foundation::{CGRect, CGSize};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};
use objc2_metal::{MTLCommandBuffer, MTLCommandBufferStatus};
use objc2_quartz_core::{CAMetalDrawable as _, CAMetalLayer};

use crate::{
    canvas_renderer::{Camera, CanvasRenderer, PIXEL_FORMAT},
    drawing::{Drawing, Layer},
    viewport::Viewport,
};

/// More frames than this would only make the canvas trail behind the hand.
const MOST_FRAMES_IN_FLIGHT: usize = 2;

/// A Metal view that shows a drawing beneath the interface of its window.
pub struct Canvas {
    view: NativeView,
    window: AnyWindowHandle,
    layer: Retained<CAMetalLayer>,
    renderer: CanvasRenderer,
    frames: VecDeque<Retained<ProtocolObject<dyn MTLCommandBuffer>>>,
    shown: Option<Frame>,
}

#[derive(Clone)]
pub struct Frame {
    pub drawing: Arc<Drawing>,
    /// Drawn over the drawing.
    pub highlight: Option<Arc<Drawing>>,
    /// How far the highlight is dragged, in millimetres.
    pub highlight_offset: [f32; 2],
    pub hidden_layers: Arc<BTreeSet<SharedString>>,
    pub viewport: Viewport,
    pub size: Size<Pixels>,
    pub scale_factor: f32,
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        let is_same_highlight = match (&self.highlight, &other.highlight) {
            (Some(one), Some(other)) => Arc::ptr_eq(one, other),
            (None, None) => true,
            _ => false,
        };
        Arc::ptr_eq(&self.drawing, &other.drawing)
            && is_same_highlight
            && self.highlight_offset == other.highlight_offset
            && self.hidden_layers == other.hidden_layers
            && self.viewport == other.viewport
            && self.size == other.size
            && self.scale_factor == other.scale_factor
    }
}

impl Canvas {
    pub fn new(window: &mut Window, cx: &mut App) -> Result<Self> {
        let renderer = CanvasRenderer::new()?;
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

    pub fn window(&self) -> AnyWindowHandle {
        self.window
    }

    pub fn view(&self) -> NativeView {
        self.view.clone()
    }

    /// Shows a frame. Returns whether it is on its way to the screen, or
    /// `false` when the graphics card is still busy with earlier ones.
    pub fn show(&mut self, frame: Frame) -> Result<bool> {
        if self.shown.as_ref() == Some(&frame) {
            return Ok(true);
        }
        self.retire_frames()?;
        if self.frames.len() >= MOST_FRAMES_IN_FLIGHT {
            return Ok(false);
        }
        let pixels = frame
            .size
            .map(|side| (side.as_f32() * frame.scale_factor).round());
        if pixels.width < 1. || pixels.height < 1. {
            return Ok(true);
        }
        let camera = Camera {
            origin: frame.viewport.origin(frame.size),
            size: [pixels.width, pixels.height],
            scale: frame.viewport.scale() * frame.scale_factor,
            point_size: frame.scale_factor,
        };
        self.layer.setContentsScale(f64::from(frame.scale_factor));
        self.layer.setDrawableSize(CGSize {
            width: f64::from(pixels.width),
            height: f64::from(pixels.height),
        });
        autoreleasepool(|_| {
            let Some(drawable) = self.layer.nextDrawable() else {
                return Ok(false);
            };
            let mut drawings = vec![(&frame.drawing, [0.; 2])];
            drawings.extend(
                frame
                    .highlight
                    .as_ref()
                    .map(|highlight| (highlight, frame.highlight_offset)),
            );
            let is_visible = |layer: &Layer| {
                let name = layer.name.as_ref();
                name.is_none_or(|name| !frame.hidden_layers.contains(name))
            };
            let commands =
                self.renderer
                    .draw(&drawings, is_visible, camera, &drawable.texture())?;
            commands.presentDrawable(ProtocolObject::from_ref(&*drawable));
            commands.commit();
            self.frames.push_back(commands);
            self.shown = Some(frame);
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
