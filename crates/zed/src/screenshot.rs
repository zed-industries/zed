use anyhow::{Context as _, Result};
use gpui::{AnyWindowHandle, VisualTestAppContext};
use image::RgbaImage;

pub(crate) fn capture(window: AnyWindowHandle, cx: &mut VisualTestAppContext) -> Result<RgbaImage> {
    let screenshot = cx.capture_screenshot(window)?;
    let size = screenshot.size();
    RgbaImage::from_raw_bgra(
        size.width.into(),
        size.height.into(),
        screenshot.into_bytes(),
    )
    .context("invalid screenshot dimensions")
}
