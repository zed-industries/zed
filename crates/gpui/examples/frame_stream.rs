#![cfg_attr(target_family = "wasm", no_main)]

//! Streams generated frames through [`RenderImage`], the same path used by
//! video players and any other source whose pixels arrive frame by frame.
//!
//! Every tick builds a new image, hands it to the view, and keeps the one it
//! replaced. The next render evicts the old image from the sprite atlas with
//! `Window::drop_image` once it is no longer painted. Without that eviction
//! the atlas keeps every frame's texture around and GPU memory grows without
//! bound.
//!
//! Frame generation here is cheap and runs on the foreground thread. A real
//! decoder should produce frames on a background thread and hand over only
//! the newest one.

#[path = "example_support/fonts.rs"]
mod example_support;

use std::{sync::Arc, time::Duration};

use gpui::{
    App, Bounds, Context, RenderImage, Window, WindowBounds, WindowOptions, div, img, prelude::*,
    px, size,
};
use gpui_platform::application;
use image::{Frame, Rgba, RgbaImage};
use smallvec::SmallVec;

const FRAME_WIDTH: u32 = 480;
const FRAME_HEIGHT: u32 = 270;
const FRAME_INTERVAL: Duration = Duration::from_millis(33);

struct FrameStream {
    frame: Option<Arc<RenderImage>>,
    /// Frame that was replaced most recently, evicted on the next render.
    previous_frame: Option<Arc<RenderImage>>,
    phase: f32,
}

impl FrameStream {
    fn new(cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(FRAME_INTERVAL).await;
                if this.update(cx, |view, cx| view.advance(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            frame: None,
            previous_frame: None,
            phase: 0.0,
        }
    }

    /// Produce the next frame and keep the one it replaces until the next
    /// render can evict it.
    fn advance(&mut self, cx: &mut Context<Self>) {
        self.phase += 0.06;
        let frame = Arc::new(generate_frame(self.phase));
        if let Some(previous) = self.frame.replace(frame) {
            self.previous_frame = Some(previous);
        }
        cx.notify();
    }
}

impl Render for FrameStream {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        // The replaced frame is no longer part of the element tree, so its
        // atlas tile can be released. GPUI defers the removal if the tile is
        // still referenced by the frame being painted.
        if let Some(previous) = self.previous_frame.take() {
            let _ = window.drop_image(previous);
        }

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .size_full()
            .bg(gpui::black())
            .text_color(gpui::white())
            .child(
                div()
                    .w(px(FRAME_WIDTH as f32))
                    .h(px(FRAME_HEIGHT as f32))
                    .rounded_md()
                    .overflow_hidden()
                    .bg(gpui::rgb(0x111111))
                    .children(self.frame.clone().map(|frame| img(frame).size_full())),
            )
            .child(
                "Each frame is a new `RenderImage`; the previous one is evicted \
                 with `Window::drop_image`.",
            )
    }
}

/// Render one frame of a moving color field.
///
/// `RenderImage` frames are BGRA, but `image::Frame` wraps an RGBA buffer, so
/// the channels are written in B, G, R, A order.
fn generate_frame(phase: f32) -> RenderImage {
    let buffer = RgbaImage::from_fn(FRAME_WIDTH, FRAME_HEIGHT, |x, y| {
        let fx = x as f32 / FRAME_WIDTH as f32;
        let fy = y as f32 / FRAME_HEIGHT as f32;
        let wave = (fx * 8.0 + phase).sin() * (fy * 6.0 - phase * 0.7).cos();
        let level = (wave * 0.5 + 0.5).clamp(0.0, 1.0);
        let red = (40.0 + 200.0 * level) as u8;
        let green = (30.0 + 140.0 * (1.0 - fy)) as u8;
        let blue = (60.0 + 160.0 * fy) as u8;
        Rgba([blue, green, red, 255])
    });
    RenderImage::new(SmallVec::from_elem(Frame::new(buffer), 1))
}

fn run_example() {
    application().run(|cx: &mut App| {
        if !example_support::load_fonts(cx) {
            return;
        }
        let bounds = Bounds::centered(None, size(px(640.0), px(480.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(FrameStream::new),
        )
        .detach_and_log_err(cx);
    });
}

#[cfg(not(target_family = "wasm"))]
fn main() {
    run_example();
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    gpui_platform::web_init();
    run_example();
}
