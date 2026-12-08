use crate::{
    Bounds, DevicePixels, Font, FontId, FontMetrics, FontRun, FontTableTag, GlyphId, Hsla,
    LineLayout, MissingGlyphSink, NoopTextSystem, Pixels, PlatformTextSystem, RenderGlyphParams,
    Size, TextRenderingMode,
};
use anyhow::Result;
use gpui_util::collections::FxHashMap;
use parking_lot::Mutex;
use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

/// A line passed to [`PlatformTextSystem::layout_line`], as recorded by [`RecordingTextSystem`].
#[derive(Clone, Debug)]
pub struct RecordedLine {
    /// The text of the line.
    pub text: String,
    /// The font runs the line was shaped with.
    pub font_runs: Vec<FontRun>,
}

/// A [`PlatformTextSystem`] for tests that records every line it shapes and lets tests control
/// the font tables it exposes, delegating everything else to an inner text system.
pub struct RecordingTextSystem {
    inner: Arc<dyn PlatformTextSystem>,
    font_data: Option<&'static [u8]>,
    font_table_overrides: Mutex<FxHashMap<FontTableTag, Vec<u8>>>,
    font_table_queries: AtomicUsize,
    shaped_lines: Mutex<Vec<RecordedLine>>,
}

impl Default for RecordingTextSystem {
    fn default() -> Self {
        Self::new(Arc::new(NoopTextSystem::new()))
    }
}

impl RecordingTextSystem {
    /// Wraps `inner`, forwarding all calls to it.
    pub fn new(inner: Arc<dyn PlatformTextSystem>) -> Self {
        Self {
            inner,
            font_data: None,
            font_table_overrides: Mutex::default(),
            font_table_queries: AtomicUsize::new(0),
            shaped_lines: Mutex::default(),
        }
    }

    /// Serves [`PlatformTextSystem::font_table`] for every font from the given raw font file
    /// instead of the inner text system.
    pub fn with_font_data(mut self, font_data: &'static [u8]) -> Self {
        self.font_data = Some(font_data);
        self
    }

    /// Makes [`PlatformTextSystem::font_table`] return `data` for `tag`, for every font.
    pub fn set_font_table_override(&self, tag: FontTableTag, data: Vec<u8>) {
        self.font_table_overrides.lock().insert(tag, data);
    }

    /// Removes all overrides set with [`Self::set_font_table_override`].
    pub fn clear_font_table_overrides(&self) {
        self.font_table_overrides.lock().clear();
    }

    /// The number of [`PlatformTextSystem::font_table`] calls made so far.
    pub fn font_table_queries(&self) -> usize {
        self.font_table_queries.load(Ordering::Relaxed)
    }

    /// All lines shaped so far, in order.
    pub fn shaped_lines(&self) -> Vec<RecordedLine> {
        self.shaped_lines.lock().clone()
    }

    /// The font run lengths of the most recently shaped line.
    pub fn last_font_run_lengths(&self) -> Vec<usize> {
        self.shaped_lines
            .lock()
            .last()
            .map(|line| line.font_runs.iter().map(|run| run.len).collect())
            .unwrap_or_default()
    }
}

impl PlatformTextSystem for RecordingTextSystem {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        self.inner.add_fonts(fonts)
    }

    fn set_missing_glyph_sink(&self, sink: Option<Arc<dyn MissingGlyphSink>>) {
        self.inner.set_missing_glyph_sink(sink)
    }

    fn all_font_names(&self) -> Vec<String> {
        self.inner.all_font_names()
    }

    fn font_id(&self, descriptor: &Font) -> Result<FontId> {
        self.inner.font_id(descriptor)
    }

    fn prewarm_fonts(&self, font_ids: &[FontId]) {
        self.inner.prewarm_fonts(font_ids)
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        self.inner.font_metrics(font_id)
    }

    fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
        self.inner.typographic_bounds(font_id, glyph_id)
    }

    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
        self.inner.advance(font_id, glyph_id)
    }

    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.inner.glyph_for_char(font_id, ch)
    }

    fn font_table(&self, font_id: FontId, tag: FontTableTag) -> Option<Vec<u8>> {
        self.font_table_queries.fetch_add(1, Ordering::Relaxed);
        if let Some(data) = self.font_table_overrides.lock().get(&tag) {
            return Some(data.clone());
        }
        match self.font_data {
            Some(font_data) => ttf_parser::RawFace::parse(font_data, 0)
                .ok()?
                .table(ttf_parser::Tag::from_bytes(&tag.0))
                .map(|table| table.to_vec()),
            None => self.inner.font_table(font_id, tag),
        }
    }

    fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        self.inner.glyph_raster_bounds(params)
    }

    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        self.inner.rasterize_glyph(params, raster_bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        self.shaped_lines.lock().push(RecordedLine {
            text: text.to_string(),
            font_runs: runs.to_vec(),
        });
        self.inner.layout_line(text, font_size, runs)
    }

    fn recommended_rendering_mode(&self, font_id: FontId, font_size: Pixels) -> TextRenderingMode {
        self.inner.recommended_rendering_mode(font_id, font_size)
    }

    fn glyph_dilation_for_color(&self, color: Hsla) -> u8 {
        self.inner.glyph_dilation_for_color(color)
    }
}
