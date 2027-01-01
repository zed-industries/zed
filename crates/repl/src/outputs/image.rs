use anyhow::Result;
use base64::{
    Engine as _, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use gpui::{App, ClipboardItem, Image, ImageFormat, ObjectFit, Pixels, RenderImage, Window, img};
use settings::Settings as _;
use std::sync::Arc;
use ui::{IntoElement, Styled, prelude::*};

use crate::outputs::{OutputContent, plain};
use crate::repl_settings::ReplSettings;

/// ImageView renders an image inline in an editor, adapting to the line height to fit the image.
pub struct ImageView {
    clipboard_image: Arc<Image>,
    height: u32,
    width: u32,
    image: Arc<RenderImage>,
}

pub const STANDARD_INDIFFERENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

impl ImageView {
    pub fn from(base64_encoded_data: &str) -> Result<Self> {
        let filtered =
            base64_encoded_data.replace(&[' ', '\n', '\t', '\r', '\x0b', '\x0c'][..], "");
        let bytes = STANDARD_INDIFFERENT.decode(filtered)?;

        let format = image::guess_format(&bytes)?;

        let mut data = image::load_from_memory_with_format(&bytes, format)?.into_rgba8();

        // Convert from RGBA to BGRA.
        for pixel in data.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }

        let height = data.height();
        let width = data.width();

        let gpui_image_data = RenderImage::new(vec![image::Frame::new(data)]);

        let format = match format {
            image::ImageFormat::Png => ImageFormat::PNG,
            image::ImageFormat::Jpeg => ImageFormat::JPEG,
            image::ImageFormat::Gif => ImageFormat::GIF,
            image::ImageFormat::WebP => ImageFormat::WEBP,
            image::ImageFormat::Tiff => ImageFormat::TIFF,
            image::ImageFormat::Bmp => ImageFormat::BMP,
            image::ImageFormat::Ico => ImageFormat::ICO,
            format => {
                anyhow::bail!("unsupported image format {format:?}");
            }
        };

        // Convert back to a GPUI image for use with the clipboard
        let clipboard_image = Arc::new(Image::from_bytes(format, bytes));

        Ok(ImageView {
            clipboard_image,
            height,
            width,
            image: Arc::new(gpui_image_data),
        })
    }

    fn scaled_size(
        &self,
        line_height: Pixels,
        max_width: Option<Pixels>,
        max_height: Option<Pixels>,
    ) -> (Pixels, Pixels) {
        let (mut height, mut width) = if self.height as f32 / f32::from(line_height)
            == u8::MAX as f32
        {
            let height = u8::MAX as f32 * line_height;
            let width = Pixels::from(self.width as f32 * f32::from(height) / self.height as f32);
            (height, width)
        } else {
            (self.height.into(), self.width.into())
        };

        let mut scale: f32 = 1.0;
        if let Some(max_width) = max_width {
            if width > max_width {
                scale = scale.min(max_width / width);
            }
        }

        if let Some(max_height) = max_height {
            if height > max_height {
                scale = scale.min(max_height / height);
            }
        }

        if scale < 1.0 {
            width *= scale;
            height *= scale;
        }

        (height, width)
    }
}

impl Render for ImageView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = ReplSettings::get_global(cx);
        let line_height = window.line_height();

        let max_width = plain::max_width_for_columns(settings.max_columns, window, cx);

        let max_height = if settings.output_max_height_lines > 0 {
            Some(line_height * settings.output_max_height_lines as f32)
        } else {
            None
        };

        let (height, width) = self.scaled_size(line_height, max_width, max_height);

        let image = self.image.clone();

        // With an explicit aspect ratio and a width, `img` leaves its height to
        // layout, so the image shrinks with the output area. Layout has already
        // applied the ratio, so `Fill` paints the laid-out bounds; `Contain`
        // would apply it again to pixel-rounded bounds and shrink thin images.
        // GPUI skips painting a zero-height image, so a very wide, thin image
        // keeps at least one device pixel of height.
        img(image)
            .w_full()
            .max_w(width)
            .min_w(px(0.))
            .min_h(px(1. / window.scale_factor()))
            .aspect_ratio(f32::from(width) / f32::from(height))
            .object_fit(ObjectFit::Fill)
    }
}

impl OutputContent for ImageView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        Some(ClipboardItem::new_image(self.clipboard_image.as_ref()))
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AvailableSpace, TestAppContext, VisualTestContext, point, px, size};
    use settings::SettingsStore;
    use std::{cell::RefCell, rc::Rc};

    fn encode_test_image(width: u32, height: u32) -> String {
        let image_buffer =
            image::ImageBuffer::from_pixel(width, height, image::Rgba([0, 0, 0, 255]));
        let image = image::DynamicImage::ImageRgba8(image_buffer);

        let mut bytes = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut bytes);
        if let Err(error) = image.write_to(&mut cursor, image::ImageFormat::Png) {
            panic!("failed to encode test image: {error}");
        }

        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn test_image_view_scaled_size_respects_limits() {
        let encoded = encode_test_image(200, 120);
        let image_view = match ImageView::from(&encoded) {
            Ok(view) => view,
            Err(error) => panic!("failed to decode image view: {error}"),
        };

        let line_height = Pixels::from(10.0);
        let max_width = Pixels::from(50.0);
        let max_height = Pixels::from(40.0);
        let (height, width) =
            image_view.scaled_size(line_height, Some(max_width), Some(max_height));

        assert_eq!(f32::from(width), 50.0);
        assert_eq!(f32::from(height), 30.0);
    }

    #[test]
    fn test_image_view_scaled_size_unbounded() {
        let encoded = encode_test_image(200, 120);
        let image_view = match ImageView::from(&encoded) {
            Ok(view) => view,
            Err(error) => panic!("failed to decode image view: {error}"),
        };

        let line_height = Pixels::from(10.0);
        let (height, width) = image_view.scaled_size(line_height, None, None);

        assert_eq!(f32::from(width), 200.0);
        assert_eq!(f32::from(height), 120.0);
    }

    /// Lays out image outputs the way a notebook code cell stacks them: beside
    /// a gutter in a row, inside the flex wrappers of `CodeCell::render`.
    /// `output_width` is the room left for outputs. Returns each image's size
    /// and checks that none extends past the cell.
    fn laid_out_sizes(
        images: &[(u32, u32)],
        output_width: f32,
        scale_factor: f32,
        cx: &mut TestAppContext,
    ) -> Vec<(f32, f32)> {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let cx: &mut VisualTestContext = &mut cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(scale_factor));
        let image_views = images
            .iter()
            .map(|&(image_width, image_height)| {
                let encoded = encode_test_image(image_width, image_height);
                cx.update(|_, cx| {
                    cx.new(|_| match ImageView::from(&encoded) {
                        Ok(view) => view,
                        Err(error) => panic!("failed to decode image view: {error}"),
                    })
                })
            })
            .collect::<Vec<_>>();
        let image_bounds = Rc::new(RefCell::new(vec![None; images.len()]));
        let gutter_width = 24.0;
        let gap = 8.0;
        let cell_width = gutter_width + gap + output_width;
        cx.draw(
            point(px(0.), px(0.)),
            size(
                AvailableSpace::Definite(px(cell_width)),
                AvailableSpace::MinContent,
            ),
            {
                let image_bounds = image_bounds.clone();
                move |_, _| {
                    h_flex()
                        .w(px(cell_width))
                        .items_start()
                        .gap(px(gap))
                        .child(div().w(px(gutter_width)).flex_none())
                        .child(
                            div().w_full().child(
                                v_flex().size_full().flex_1().child(div().w_full().children(
                                    image_views.into_iter().enumerate().map(
                                        |(index, image_view)| {
                                            let image_bounds = image_bounds.clone();
                                            div()
                                                .on_children_prepainted(
                                                    move |children_bounds, _, _| {
                                                        image_bounds.borrow_mut()[index] =
                                                            children_bounds.first().copied();
                                                    },
                                                )
                                                .child(image_view)
                                        },
                                    ),
                                )),
                            ),
                        )
                }
            },
        );
        image_bounds
            .borrow()
            .iter()
            .map(|bounds| match bounds {
                Some(bounds) => {
                    assert!(
                        f32::from(bounds.right()) <= cell_width,
                        "image output extends past the cell: {bounds:?}"
                    );
                    (f32::from(bounds.size.width), f32::from(bounds.size.height))
                }
                None => panic!("image output was not laid out"),
            })
            .collect()
    }

    #[gpui::test]
    fn test_image_view_shrinks_to_fit_narrow_output(cx: &mut TestAppContext) {
        assert_eq!(
            laid_out_sizes(&[(800, 400)], 300.0, 1.0, cx),
            [(300.0, 150.0)]
        );
    }

    #[gpui::test]
    fn test_image_view_does_not_upscale_small_images(cx: &mut TestAppContext) {
        assert_eq!(
            laid_out_sizes(&[(100, 50)], 300.0, 1.0, cx),
            [(100.0, 50.0)]
        );
    }

    #[gpui::test]
    fn test_image_view_keeps_thin_images_visible(cx: &mut TestAppContext) {
        let scale_factor = 2.0;
        let sizes = laid_out_sizes(&[(1024, 1)], 200.0, scale_factor, cx);
        assert_eq!(
            sizes,
            [(200.0, 1.0 / scale_factor)],
            "a thin image must keep one device pixel of height"
        );
    }

    #[gpui::test]
    fn test_image_view_width_ignores_thin_sibling(cx: &mut TestAppContext) {
        let chart_alone = laid_out_sizes(&[(800, 400)], 300.0, 2.0, cx)[0];
        let with_thin_image = laid_out_sizes(&[(800, 400), (4096, 1)], 300.0, 2.0, cx);
        assert_eq!(
            with_thin_image[0], chart_alone,
            "a thin image below must not change the chart's size"
        );
        assert_eq!(with_thin_image[1].0, chart_alone.0);
    }

    #[gpui::test]
    fn test_image_view_follows_output_width_by_single_pixels(cx: &mut TestAppContext) {
        assert_eq!(laid_out_sizes(&[(1024, 3)], 512.0, 1.0, cx)[0].0, 512.0);
    }

    #[gpui::test]
    fn test_image_view_follows_output_width_one_pixel_wider(cx: &mut TestAppContext) {
        assert_eq!(laid_out_sizes(&[(1024, 3)], 513.0, 1.0, cx)[0].0, 513.0);
    }
}
