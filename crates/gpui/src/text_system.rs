mod font_fallbacks;
mod font_features;
mod line;
mod line_layout;
mod line_wrapper;

pub use font_fallbacks::*;
pub use font_features::*;
pub use line::*;
pub use line_layout::*;
pub use line_wrapper::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    Bounds, DevicePixels, Hsla, Pixels, PlatformTextSystem, Point, Result, SharedString, Size,
    StrikethroughStyle, TextRenderingMode, UnderlineStyle, px,
};
use anyhow::Context as _;
use core::fmt;
use derive_more::{Add, Deref, FromStr, Sub};
use gpui_util::{
    canonical_float_bits,
    collections::{FxHashMap, FxHashSet},
};
use itertools::Itertools;
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use smallvec::{SmallVec, smallvec};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    cmp,
    collections::VecDeque,
    fmt::{Debug, Display, Formatter},
    hash::{Hash, Hasher},
    ops::{Deref, DerefMut, Range},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

/// An opaque identifier for a specific font.
#[derive(Hash, PartialEq, Eq, Clone, Copy, Debug)]
#[repr(C)]
pub struct FontId(pub usize);

/// An opaque identifier for a specific font family.
#[derive(Hash, PartialEq, Eq, Clone, Copy, Debug)]
pub struct FontFamilyId(pub usize);

/// Number of subpixel glyph variants along the X axis.
pub const SUBPIXEL_VARIANTS_X: u8 = 4;

/// Number of subpixel glyph variants along the Y axis.
pub const SUBPIXEL_VARIANTS_Y: u8 = 1;

// Leave enough room below the underline for its stroke while keeping it below the baseline.
const UNDERLINE_DESCENT_OFFSET_FACTOR: f32 = 0.618;

/// Returns the vertical offset used to paint an underline within a line.
pub fn underline_y_offset(line_height: Pixels, ascent: Pixels, descent: Pixels) -> Pixels {
    let padding_top = (line_height - ascent - descent) / 2.;
    padding_top + ascent + descent * UNDERLINE_DESCENT_OFFSET_FACTOR
}

const MAX_REPORTED_MISSING_GLYPHS: usize = 1024;

/// The spacing behavior required of a fallback font.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum FallbackFontClass {
    /// A proportionally spaced fallback font.
    Proportional,
    /// A fixed-width fallback font.
    Monospace,
}

/// A grapheme cluster that could not be represented by any available font.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct MissingGlyph {
    grapheme: SharedString,
    font_class: FallbackFontClass,
}

impl MissingGlyph {
    /// Creates a missing-glyph report.
    pub fn new(grapheme: SharedString, font_class: FallbackFontClass) -> Self {
        Self {
            grapheme,
            font_class,
        }
    }

    /// Returns the unresolved grapheme cluster.
    pub fn grapheme(&self) -> &str {
        &self.grapheme
    }

    /// Returns the spacing behavior required of a fallback font.
    pub fn font_class(&self) -> FallbackFontClass {
        self.font_class
    }
}

/// Accepts missing glyphs detected by a platform text system.
pub trait MissingGlyphSink: Send + Sync {
    /// Reports grapheme clusters that exhausted font fallback.
    fn report(&self, missing_glyphs: Vec<MissingGlyph>);
}

#[derive(Default)]
struct MissingGlyphState {
    reported: FxHashSet<MissingGlyph>,
    reported_order: VecDeque<MissingGlyph>,
    generation: usize,
}

impl MissingGlyphState {
    fn reset(&mut self, generation: usize) {
        self.reported.clear();
        self.reported_order.clear();
        self.generation = generation;
    }
}

struct QueuedMissingGlyph {
    generation: usize,
    missing_glyph: MissingGlyph,
}

/// Collects missing-glyph reports without invoking application code during layout.
struct MissingGlyphReporter {
    generation: Arc<AtomicUsize>,
    sender: async_channel::Sender<QueuedMissingGlyph>,
}

impl MissingGlyphSink for MissingGlyphReporter {
    fn report(&self, missing_glyphs: Vec<MissingGlyph>) {
        if self.sender.is_closed() {
            return;
        }

        let generation = self.generation.load(Ordering::Acquire);
        // Repetitions within a line must not fill the queue before its other
        // missing glyphs. Cross-report deduplication belongs to the receiver.
        for missing_glyph in missing_glyphs.into_iter().unique() {
            let queued = QueuedMissingGlyph {
                generation,
                missing_glyph,
            };
            if self.sender.try_send(queued).is_err() {
                break;
            }
        }
    }
}

impl MissingGlyphReporter {
    fn reset(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

/// Receives batches of grapheme clusters that exhausted font fallback.
pub(crate) struct MissingGlyphReceiver {
    state: MissingGlyphState,
    generation: Arc<AtomicUsize>,
    receiver: async_channel::Receiver<QueuedMissingGlyph>,
}

impl MissingGlyphReceiver {
    /// Waits until at least one new missing glyph has been observed.
    ///
    /// # Errors
    ///
    /// Returns [`async_channel::RecvError`] if the reporting channel is closed.
    pub(crate) async fn recv(
        &mut self,
    ) -> std::result::Result<Vec<MissingGlyph>, async_channel::RecvError> {
        loop {
            let queued = self.receiver.recv().await?;
            let mut missing_glyphs = Vec::new();
            for queued in std::iter::once(queued)
                .chain(std::iter::from_fn(|| self.receiver.try_recv().ok()))
                .take(MAX_REPORTED_MISSING_GLYPHS)
            {
                let generation = self.generation.load(Ordering::Acquire);
                if self.state.generation != generation {
                    self.state.reset(generation);
                    missing_glyphs.clear();
                }
                if queued.generation != generation
                    || !self.state.reported.insert(queued.missing_glyph.clone())
                {
                    continue;
                }
                self.state
                    .reported_order
                    .push_back(queued.missing_glyph.clone());
                missing_glyphs.push(queued.missing_glyph);
                if self.state.reported.len() > MAX_REPORTED_MISSING_GLYPHS
                    && let Some(expired) = self.state.reported_order.pop_front()
                {
                    self.state.reported.remove(&expired);
                }
            }
            if !missing_glyphs.is_empty() {
                return Ok(missing_glyphs);
            }
            // A producer can keep refilling the queue with already-reported
            // glyphs. Bound work per poll even when every report is filtered out.
            let mut yielded = false;
            std::future::poll_fn(|cx| {
                if std::mem::replace(&mut yielded, true) {
                    std::task::Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            })
            .await;
        }
    }
}

impl Drop for MissingGlyphReceiver {
    fn drop(&mut self) {
        self.receiver.close();
        while self.receiver.try_recv().is_ok() {}
    }
}

/// The GPUI text rendering sub system.
pub struct TextSystem {
    platform_text_system: Arc<dyn PlatformTextSystem>,
    font_ids_by_font: RwLock<FxHashMap<Font, CachedFont>>,
    font_metrics: RwLock<FxHashMap<FontId, FontMetrics>>,
    raster_bounds: RwLock<FxHashMap<RenderGlyphParams, Bounds<DevicePixels>>>,
    /// Which printable-ASCII decoration boundaries can be dropped when coalescing font runs.
    run_merge_policies: RwLock<FxHashMap<FontId, RunMergePolicy>>,
    wrapper_pool: Mutex<FxHashMap<FontIdWithSize, Vec<CharWidthCache>>>,
    fallback_font_stack: SmallVec<[Font; 2]>,
    font_generation: Arc<AtomicUsize>,
    missing_glyph_reporter: Arc<MissingGlyphReporter>,
    missing_glyph_receiver: Mutex<Option<MissingGlyphReceiver>>,
}

#[derive(Clone)]
enum CachedFont {
    Direct(FontId),
    Fallback(FontId),
    Missing(Arc<anyhow::Error>),
}

impl TextSystem {
    /// Create a new TextSystem with the given platform text system.
    pub fn new(platform_text_system: Arc<dyn PlatformTextSystem>) -> Self {
        let (sender, receiver) = async_channel::bounded(MAX_REPORTED_MISSING_GLYPHS);
        let missing_glyph_generation = Arc::<AtomicUsize>::default();
        TextSystem {
            platform_text_system,
            font_metrics: RwLock::default(),
            raster_bounds: RwLock::default(),
            run_merge_policies: RwLock::default(),
            font_ids_by_font: RwLock::default(),
            wrapper_pool: Mutex::default(),
            fallback_font_stack: smallvec![
                // TODO: Remove this when Linux have implemented setting fallbacks.
                font(".ZedMono"),
                font(".ZedSans"),
                font("Helvetica"),
                font("Segoe UI"),     // Windows
                font("Ubuntu"),       // Gnome (Ubuntu)
                font("Adwaita Sans"), // Gnome 47
                font("Cantarell"),    // Gnome
                font("Noto Sans"),    // KDE
                font("DejaVu Sans"),
                font("Arial"), // macOS, Windows
            ],
            font_generation: Arc::default(),
            missing_glyph_reporter: Arc::new(MissingGlyphReporter {
                generation: missing_glyph_generation.clone(),
                sender,
            }),
            missing_glyph_receiver: Mutex::new(Some(MissingGlyphReceiver {
                state: MissingGlyphState::default(),
                generation: missing_glyph_generation,
                receiver,
            })),
        }
    }

    /// Get sorted, unique font family names available to the platform text system.
    ///
    /// Includes fonts registered with [`Self::add_fonts`].
    pub fn all_font_names(&self) -> Vec<String> {
        let mut names = self.platform_text_system.all_font_names();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Add a font's data to the text system.
    ///
    /// Cached font resolution and line layouts are invalidated after installation.
    /// Layouts already in progress may complete against the previous font set.
    pub fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        self.platform_text_system.add_fonts(fonts)?;
        self.font_ids_by_font.write().clear();
        self.run_merge_policies.write().clear();
        self.missing_glyph_reporter.reset();
        self.font_generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Takes the receiver for missing-glyph reports.
    ///
    /// Only one receiver is available for each text system. Returns `None` when
    /// the receiver was already taken or another caller is taking it.
    pub(crate) fn take_missing_glyph_receiver(&self) -> Option<MissingGlyphReceiver> {
        self.missing_glyph_receiver
            .try_lock()
            .and_then(|mut receiver| receiver.take())
    }

    pub(crate) fn enable_missing_glyph_reporting(&self) {
        self.platform_text_system
            .set_missing_glyph_sink(Some(self.missing_glyph_reporter.clone()));
    }

    pub(crate) fn disable_missing_glyph_reporting(&self) {
        self.platform_text_system.set_missing_glyph_sink(None);
        self.missing_glyph_reporter.reset();
    }

    #[cfg(test)]
    pub(crate) fn report_missing_glyphs_in_test(&self, missing_glyphs: Vec<MissingGlyph>) {
        self.missing_glyph_reporter.report(missing_glyphs);
    }

    /// Get the Font for the Font Id.
    pub fn get_font_for_id(&self, id: FontId) -> Option<Font> {
        let lock = self.font_ids_by_font.read();
        lock.iter()
            .filter_map(|(font, result)| match result {
                CachedFont::Direct(font_id) if *font_id == id => Some(font.clone()),
                _ => None,
            })
            .next()
    }

    /// Resolves the specified font, falling back to the default font stack if
    /// the font fails to load.
    ///
    /// # Panics
    ///
    /// Panics if the font and none of the fallbacks can be resolved.
    pub fn resolve_font(&self, font: &Font) -> FontId {
        if let Some(CachedFont::Direct(font_id) | CachedFont::Fallback(font_id)) =
            self.font_ids_by_font.read().get(font)
        {
            return *font_id;
        }
        self.resolve_font_uncached(font)
    }

    /// Prewarm any system font caches needed to shape text.
    ///
    /// This may be expensive, so callers should generally invoke it on a
    /// background executor. Missing entries are still populated on demand by
    /// the normal shaping path.
    pub fn prewarm_fonts(&self, fonts: &[Font]) {
        let mut font_ids = SmallVec::<[FontId; 8]>::new();
        for font in fonts {
            let font_id = self.resolve_font(font);
            if !font_ids.contains(&font_id) {
                font_ids.push(font_id);
            }
        }
        self.platform_text_system.prewarm_fonts(&font_ids);
    }

    /// Get the bounding box for the given font and font size.
    /// A font's bounding box is the smallest rectangle that could enclose all glyphs
    /// in the font. superimposed over one another.
    pub fn bounding_box(&self, font_id: FontId, font_size: Pixels) -> Bounds<Pixels> {
        self.read_metrics(font_id, |metrics| metrics.bounding_box(font_size))
    }

    /// Get the typographic bounds for the given character, in the given font and size.
    pub fn typographic_bounds(
        &self,
        font_id: FontId,
        font_size: Pixels,
        character: char,
    ) -> Result<Bounds<Pixels>> {
        let glyph_id = self
            .platform_text_system
            .glyph_for_char(font_id, character)
            .with_context(|| format!("glyph not found for character '{character}'"))?;
        let bounds = self
            .platform_text_system
            .typographic_bounds(font_id, glyph_id)?;
        Ok(self.read_metrics(font_id, |metrics| {
            (bounds / metrics.units_per_em as f32 * font_size.0).map(px)
        }))
    }

    /// Get the advance width for the given character, in the given font and size.
    pub fn advance(&self, font_id: FontId, font_size: Pixels, ch: char) -> Result<Size<Pixels>> {
        let glyph_id = self
            .platform_text_system
            .glyph_for_char(font_id, ch)
            .with_context(|| format!("glyph not found for character '{ch}'"))?;
        let result = self.platform_text_system.advance(font_id, glyph_id)?
            / self.units_per_em(font_id) as f32;

        Ok(result * font_size)
    }

    // Consider removing this?
    /// Returns the shaped layout width of for the given character, in the given font and size.
    pub fn layout_width(&self, font_id: FontId, font_size: Pixels, ch: char) -> Pixels {
        let mut buffer = [0; 4];
        let buffer = ch.encode_utf8(&mut buffer);
        self.platform_text_system
            .layout_line(
                buffer,
                font_size,
                &[FontRun {
                    len: buffer.len(),
                    font_id,
                }],
            )
            .width
    }

    /// Returns the width of an `em`.
    ///
    /// Uses the width of the `m` character in the given font and size.
    pub fn em_width(&self, font_id: FontId, font_size: Pixels) -> Result<Pixels> {
        Ok(self.typographic_bounds(font_id, font_size, 'm')?.size.width)
    }

    /// Returns the advance width of an `em`.
    ///
    /// Uses the advance width of the `m` character in the given font and size.
    pub fn em_advance(&self, font_id: FontId, font_size: Pixels) -> Result<Pixels> {
        Ok(self.advance(font_id, font_size, 'm')?.width)
    }

    /// Returns the width of an `ch`.
    ///
    /// Uses the width of the `0` character in the given font and size.
    pub fn ch_width(&self, font_id: FontId, font_size: Pixels) -> Result<Pixels> {
        Ok(self.typographic_bounds(font_id, font_size, '0')?.size.width)
    }

    /// Returns the advance width of an `ch`.
    ///
    /// Uses the advance width of the `0` character in the given font and size.
    pub fn ch_advance(&self, font_id: FontId, font_size: Pixels) -> Result<Pixels> {
        Ok(self.advance(font_id, font_size, '0')?.width)
    }

    /// Get the number of font size units per 'em square',
    /// Per MDN: "an abstract square whose height is the intended distance between
    /// lines of type in the same type size"
    pub fn units_per_em(&self, font_id: FontId) -> u32 {
        self.read_metrics(font_id, |metrics| metrics.units_per_em)
    }

    /// Get the height of a capital letter in the given font and size.
    pub fn cap_height(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.read_metrics(font_id, |metrics| metrics.cap_height(font_size))
    }

    /// Get the height of the x character in the given font and size.
    pub fn x_height(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.read_metrics(font_id, |metrics| metrics.x_height(font_size))
    }

    /// Get the recommended distance from the baseline for the given font
    pub fn ascent(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.read_metrics(font_id, |metrics| metrics.ascent(font_size))
    }

    /// Get the recommended distance below the baseline for the given font,
    /// in single spaced text.
    pub fn descent(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.read_metrics(font_id, |metrics| metrics.descent(font_size))
    }

    /// Get the recommended baseline offset for the given font and line height.
    pub fn baseline_offset(
        &self,
        font_id: FontId,
        font_size: Pixels,
        line_height: Pixels,
    ) -> Pixels {
        self.read_metrics(font_id, |metrics| {
            metrics.baseline_offset(font_size, line_height)
        })
    }

    fn read_metrics<T>(&self, font_id: FontId, read: impl FnOnce(&FontMetrics) -> T) -> T {
        if let Some(metrics) = self.font_metrics.read().get(&font_id) {
            return read(metrics);
        }

        let lock = self.font_metrics.upgradable_read();
        if let Some(metrics) = lock.get(&font_id) {
            read(metrics)
        } else {
            let mut lock = RwLockUpgradableReadGuard::upgrade(lock);
            let metrics = lock
                .entry(font_id)
                .or_insert_with(|| self.platform_text_system.font_metrics(font_id));
            read(metrics)
        }
    }

    /// Returns a handle to a line wrapper, for the given font and font size.
    pub fn line_wrapper(self: &Arc<Self>, font: Font, font_size: Pixels) -> LineWrapperHandle {
        let lock = &mut self.wrapper_pool.lock();
        let font_id = self.resolve_font(&font);
        let char_widths = lock
            .entry(FontIdWithSize { font_id, font_size })
            .or_default()
            .pop()
            .unwrap_or_default();
        let wrapper = LineWrapper::new(font_id, font_size, self.clone(), char_widths);

        LineWrapperHandle {
            wrapper: Some(wrapper),
            text_system: self.clone(),
        }
    }

    /// Get the rasterized size and location of a specific, rendered glyph.
    pub(crate) fn raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        if let Some(bounds) = self.raster_bounds.read().get(params) {
            return Ok(*bounds);
        }

        let raster_bounds = self.raster_bounds.upgradable_read();
        if let Some(bounds) = raster_bounds.get(params) {
            Ok(*bounds)
        } else {
            let mut raster_bounds = RwLockUpgradableReadGuard::upgrade(raster_bounds);
            let bounds = self.platform_text_system.glyph_raster_bounds(params)?;
            raster_bounds.insert(params.clone(), bounds);
            Ok(bounds)
        }
    }

    pub(crate) fn rasterize_glyph_with_bounds(
        &self,
        params: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        self.platform_text_system
            .rasterize_glyph(params, raster_bounds)
    }

    /// Returns the dilation level to use for a glyph painted in the given color.
    pub(crate) fn glyph_dilation_for_color(&self, color: Hsla) -> u8 {
        self.platform_text_system.glyph_dilation_for_color(color)
    }

    /// Returns the text rendering mode recommended by the platform for the given font and size.
    /// The return value will never be [`TextRenderingMode::PlatformDefault`].
    pub(crate) fn recommended_rendering_mode(
        &self,
        font_id: FontId,
        font_size: Pixels,
    ) -> TextRenderingMode {
        self.platform_text_system
            .recommended_rendering_mode(font_id, font_size)
    }

    /// Classifies which printable ASCII decoration boundaries can be merged without altering any
    /// glyph substitution (ligatures or contextual alternates):
    /// - [`RunMergePolicy::ExactAsciiPairs`] built directly from the font's OpenType `GSUB`/`GDEF`
    ///   and Apple AAT `morx` tables via `ttf-parser`.
    /// - [`RunMergePolicy::None`] when the platform does not expose raw tables, the font carries
    ///   legacy `mort` / Graphite `Silf` / unsupported `morx` tables, or table parsing is
    ///   incomplete.
    ///
    /// Positioning tables (`GPOS`, `kern`, `kerx`) are intentionally not treated as split
    /// boundaries because kerning keeps separate glyphs with their own colors and avoids text
    /// jitter across color changes.
    fn run_merge_policy(&self, font_id: FontId) -> RunMergePolicy {
        if let Some(policy) = self.run_merge_policies.read().get(&font_id) {
            return policy.clone();
        }
        self.run_merge_policy_uncached(font_id)
    }

    #[cold]
    #[inline(never)]
    fn run_merge_policy_uncached(&self, font_id: FontId) -> RunMergePolicy {
        let generation = self.font_generation.load(Ordering::Acquire);
        let policy = compute_run_merge_policy(self.platform_text_system.as_ref(), font_id);

        let mut policies = self.run_merge_policies.write();
        if self.font_generation.load(Ordering::Acquire) == generation {
            policies.insert(font_id, policy.clone());
        }
        policy
    }

    fn resolve_font_uncached(&self, font: &Font) -> FontId {
        let mut font_error = None;
        let font_id = {
            let mut font_ids = self.font_ids_by_font.upgradable_read();
            if let Some(CachedFont::Direct(font_id) | CachedFont::Fallback(font_id)) =
                font_ids.get(font)
            {
                return *font_id;
            }

            let mut lookup_font = |candidate: &Font| {
                let cached = if let Some(cached) = font_ids.get(candidate) {
                    cached.clone()
                } else {
                    let cached = match self.platform_text_system.font_id(candidate) {
                        Ok(font_id) => CachedFont::Direct(font_id),
                        Err(error) => CachedFont::Missing(Arc::new(error)),
                    };
                    font_ids.with_upgraded(|font_ids| {
                        font_ids.insert(candidate.clone(), cached.clone());
                    });
                    cached
                };
                match cached {
                    CachedFont::Direct(font_id) => Some(font_id),
                    CachedFont::Fallback(_) => None,
                    CachedFont::Missing(error) => {
                        if candidate == font {
                            font_error = Some(error);
                        }
                        None
                    }
                }
            };

            if let Some(font_id) = lookup_font(font) {
                Some(font_id)
            } else {
                let font_id = self.fallback_font_stack.iter().find_map(lookup_font);
                if let Some(font_id) = font_id {
                    font_ids.with_upgraded(|font_ids| {
                        font_ids.insert(font.clone(), CachedFont::Fallback(font_id));
                    });
                }
                font_id
            }
        };
        if let Some(error) = font_error {
            log::warn!("failed to load font {font:?}: {error:#}");
        }
        font_id.unwrap_or_else(|| {
            panic!(
                "failed to resolve font '{}' or any of the fallbacks: {}",
                font.family,
                self.fallback_font_stack
                    .iter()
                    .map(|fallback| &fallback.family)
                    .join(", ")
            );
        })
    }
}

const MAX_DENSE_FONT_METRICS: usize = 256;

struct WindowFontCache {
    font_generation: usize,
    font_ids_by_font: FxHashMap<Font, FontId>,
    font_metrics: Vec<Option<FontMetrics>>,
}

const MAX_RUN_MERGE_POLICY_ENTRIES: usize = 256;
const ASCII_PRINTABLE_START: u8 = b' ';
const ASCII_PRINTABLE_END: u8 = b'~';
const ASCII_PRINTABLE_COUNT: usize = (ASCII_PRINTABLE_END - ASCII_PRINTABLE_START + 1) as usize;
const ALL_PRINTABLE_ASCII_MASK: u128 = (1u128 << ASCII_PRINTABLE_COUNT) - 1;

#[derive(Default)]
struct RunMergePolicyCache {
    entries: FxHashMap<FontId, RunMergePolicy>,
    order: VecDeque<FontId>,
}

impl RunMergePolicyCache {
    fn get(&self, font_id: &FontId) -> Option<&RunMergePolicy> {
        self.entries.get(font_id)
    }

    fn insert(&mut self, font_id: FontId, policy: RunMergePolicy) {
        if let Some(existing) = self.entries.get_mut(&font_id) {
            *existing = policy;
            return;
        }
        if self.entries.len() >= MAX_RUN_MERGE_POLICY_ENTRIES
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(font_id, policy);
        self.order.push_back(font_id);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RunMergePolicy {
    /// Keep runs split at every decoration boundary.
    None,
    /// Exact printable-ASCII pair interaction table parsed from the font's substitution tables
    /// (`GSUB` and Apple AAT `morx`). Bit `(after - b' ')` in `pairs[before - b' ']` is set
    /// whenever `before | after` can interact in a multi-glyph substitution rule.
    ExactAsciiPairs(Arc<[u128; ASCII_PRINTABLE_COUNT]>),
}

/// The GPUI text layout subsystem.
#[derive(Deref)]
pub struct WindowTextSystem {
    line_layout_cache: LineLayoutCache,
    font_runs_buffer: Cell<Vec<FontRun>>,
    font_cache: RefCell<WindowFontCache>,
    #[deref]
    text_system: Arc<TextSystem>,
}

impl WindowTextSystem {
    /// Create a new WindowTextSystem with the given TextSystem.
    pub fn new(text_system: Arc<TextSystem>) -> Self {
        let font_generation = text_system.font_generation.load(Ordering::Acquire);
        Self {
            line_layout_cache: LineLayoutCache::new(
                text_system.platform_text_system.clone(),
                text_system.font_generation.clone(),
            ),
            font_runs_buffer: Cell::default(),
            font_cache: RefCell::new(WindowFontCache {
                font_generation,
                font_ids_by_font: FxHashMap::default(),
                font_metrics: Vec::new(),
            }),
            text_system,
        }
    }

    /// See [`TextSystem::resolve_font`].
    pub fn resolve_font(&self, font: &Font) -> FontId {
        let generation = self.font_generation();
        {
            let mut cache = self.font_cache.borrow_mut();
            if cache.font_generation != generation {
                cache.font_ids_by_font.clear();
                cache.font_generation = generation;
            }
            if let Some(&font_id) = cache.font_ids_by_font.get(font) {
                return font_id;
            }
        }

        let font_id = self.text_system.resolve_font(font);
        let mut cache = self.font_cache.borrow_mut();
        if cache.font_generation == self.font_generation() {
            cache.font_ids_by_font.insert(font.clone(), font_id);
        }
        font_id
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        if let Some(Some(metrics)) = self.font_cache.borrow().font_metrics.get(font_id.0) {
            return *metrics;
        }
        let metrics = self.text_system.read_metrics(font_id, |metrics| *metrics);
        if font_id.0 < MAX_DENSE_FONT_METRICS {
            let mut cache = self.font_cache.borrow_mut();
            if cache.font_metrics.len() <= font_id.0 {
                cache.font_metrics.resize(font_id.0 + 1, None);
            }
            cache.font_metrics[font_id.0] = Some(metrics);
        }
        metrics
    }

    /// See [`TextSystem::bounding_box`].
    pub fn bounding_box(&self, font_id: FontId, font_size: Pixels) -> Bounds<Pixels> {
        self.font_metrics(font_id).bounding_box(font_size)
    }

    /// See [`TextSystem::units_per_em`].
    pub fn units_per_em(&self, font_id: FontId) -> u32 {
        self.font_metrics(font_id).units_per_em
    }

    /// See [`TextSystem::cap_height`].
    pub fn cap_height(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.font_metrics(font_id).cap_height(font_size)
    }

    /// See [`TextSystem::x_height`].
    pub fn x_height(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.font_metrics(font_id).x_height(font_size)
    }

    /// See [`TextSystem::ascent`].
    pub fn ascent(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.font_metrics(font_id).ascent(font_size)
    }

    /// See [`TextSystem::descent`].
    pub fn descent(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.font_metrics(font_id).descent(font_size)
    }

    /// See [`TextSystem::baseline_offset`].
    pub fn baseline_offset(
        &self,
        font_id: FontId,
        font_size: Pixels,
        line_height: Pixels,
    ) -> Pixels {
        self.font_metrics(font_id)
            .baseline_offset(font_size, line_height)
    }

    /// Changes whenever fonts are added, which can change how any text is shaped.
    pub(crate) fn font_generation(&self) -> usize {
        self.text_system.font_generation.load(Ordering::Acquire)
    }

    pub(crate) fn layout_index(&self) -> LineLayoutIndex {
        self.line_layout_cache.layout_index()
    }

    pub(crate) fn reuse_layouts(&self, index: Range<LineLayoutIndex>) {
        self.line_layout_cache.reuse_layouts(index)
    }

    pub(crate) fn truncate_layouts(&self, index: LineLayoutIndex) {
        self.line_layout_cache.truncate_layouts(index)
    }

    #[cfg(test)]
    pub(crate) fn last_frame_wrapped_line_count(&self) -> usize {
        self.line_layout_cache.last_frame_wrapped_line_count()
    }

    /// Shape the given line, at the given font_size, for painting to the screen.
    /// Subsets of the line can be styled independently with the `runs` parameter.
    ///
    /// Note that this method can only shape a single line of text. It will panic
    /// if the text contains newlines. If you need to shape multiple lines of text,
    /// use [`Self::shape_text`] instead.
    pub fn shape_line(
        &self,
        text: SharedString,
        font_size: Pixels,
        runs: &[TextRun],
        force_width: Option<Pixels>,
    ) -> ShapedLine {
        debug_assert!(
            text.find('\n').is_none(),
            "text argument should not contain newlines"
        );

        let mut decoration_runs = SmallVec::<[DecorationRun; 32]>::new();
        for run in runs {
            if let Some(last_run) = decoration_runs.last_mut()
                && last_run.color == run.color
                && last_run.underline == run.underline
                && last_run.strikethrough == run.strikethrough
                && last_run.background_color == run.background_color
            {
                last_run.len += run.len as u32;
                continue;
            }
            decoration_runs.push(DecorationRun {
                len: run.len as u32,
                color: run.color,
                background_color: run.background_color,
                underline: run.underline,
                strikethrough: run.strikethrough,
            });
        }

        let layout = self.layout_line(&text, font_size, runs, force_width);

        ShapedLine {
            layout,
            text,
            decoration_runs,
        }
    }

    /// Shape a multi line string of text, at the given font_size, for painting to the screen.
    /// Subsets of the text can be styled independently with the `runs` parameter.
    /// If `wrap_width` is provided, the line breaks will be adjusted to fit within the given width.
    pub fn shape_text(
        &self,
        text: SharedString,
        font_size: Pixels,
        runs: &[TextRun],
        wrap_width: Option<Pixels>,
        line_clamp: Option<usize>,
    ) -> Result<SmallVec<[WrappedLine; 1]>> {
        let mut runs = runs.iter().filter(|run| run.len > 0).cloned().peekable();
        let mut font_runs = FontRunBuilder::new(self);

        let mut lines = SmallVec::new();
        let max_wrap_lines = line_clamp;
        let mut wrapped_lines = 0;

        let mut process_line = |line_text: SharedString, line_start, line_end| {
            font_runs.clear();

            let mut decoration_runs = <Vec<DecorationRun>>::new();
            let mut run_start = line_start;
            while run_start < line_end {
                let Some(run) = runs.peek_mut() else {
                    log::warn!("`TextRun`s do not cover the entire to be shaped text");
                    break;
                };

                let run_len_within_line = cmp::min(line_end - run_start, run.len);

                let glyph_decoration_changed = match decoration_runs.last_mut() {
                    Some(last_run) => {
                        let same_glyph_decoration = last_run.color == run.color
                            && last_run.underline == run.underline
                            && last_run.strikethrough == run.strikethrough;
                        if same_glyph_decoration
                            && last_run.background_color == run.background_color
                        {
                            last_run.len += run_len_within_line as u32;
                        } else {
                            decoration_runs.push(DecorationRun {
                                len: run_len_within_line as u32,
                                color: run.color,
                                background_color: run.background_color,
                                underline: run.underline,
                                strikethrough: run.strikethrough,
                            });
                        }
                        !same_glyph_decoration
                    }
                    None => {
                        decoration_runs.push(DecorationRun {
                            len: run_len_within_line as u32,
                            color: run.color,
                            background_color: run.background_color,
                            underline: run.underline,
                            strikethrough: run.strikethrough,
                        });
                        true
                    }
                };

                let font_id = self.resolve_font(&run.font);
                font_runs.push(
                    &line_text,
                    run_start - line_start,
                    run_len_within_line,
                    font_id,
                    glyph_decoration_changed,
                );

                // Preserve the remainder of the run for the next line
                run.len -= run_len_within_line;
                if run.len == 0 {
                    runs.next();
                }
                run_start += run_len_within_line;
            }

            let layout = self.line_layout_cache.layout_wrapped_line(
                &line_text,
                font_size,
                font_runs.as_slice(),
                wrap_width,
                max_wrap_lines.map(|max| max.saturating_sub(wrapped_lines)),
            );
            wrapped_lines += layout.wrap_boundaries.len();

            lines.push(WrappedLine {
                layout,
                decoration_runs,
                text: line_text,
            });

            // Skip `\n` character.
            if let Some(run) = runs.peek_mut() {
                run.len -= 1;
                if run.len == 0 {
                    runs.next();
                }
            }
        };

        let mut split_lines = text.split('\n');

        // Special case single lines to prevent allocating a sharedstring
        if let Some(first_line) = split_lines.next()
            && let Some(second_line) = split_lines.next()
        {
            let mut line_start = 0;
            process_line(
                SharedString::new(first_line),
                line_start,
                line_start + first_line.len(),
            );
            line_start += first_line.len() + '\n'.len_utf8();
            process_line(
                SharedString::new(second_line),
                line_start,
                line_start + second_line.len(),
            );
            for line_text in split_lines {
                line_start += line_text.len() + '\n'.len_utf8();
                process_line(
                    SharedString::new(line_text),
                    line_start,
                    line_start + line_text.len(),
                );
            }
        } else {
            let end = text.len();
            process_line(text, 0, end);
        }

        self.font_runs_buffer.set(font_runs.finish());

        Ok(lines)
    }

    pub(crate) fn finish_frame(&self) {
        self.line_layout_cache.finish_frame()
    }

    /// Layout the given line of text, at the given font_size.
    /// Subsets of the line can be styled independently with the `runs` parameter.
    /// Generally, you should prefer to use [`Self::shape_line`] instead, which
    /// can be painted directly.
    pub fn layout_line<Text>(
        &self,
        text: Text,
        font_size: Pixels,
        runs: &[TextRun],
        force_width: Option<Pixels>,
    ) -> Arc<LineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let font_runs = self.font_runs(text.as_ref(), runs);
        let layout = self
            .line_layout_cache
            .layout_line(text, font_size, &font_runs, force_width);
        self.font_runs_buffer.set(font_runs);
        layout
    }

    fn font_runs(&self, text: &str, runs: &[TextRun]) -> Vec<FontRun> {
        let mut last_run = None::<&TextRun>;
        let mut font_runs = FontRunBuilder::new(self);

        let mut run_start = 0;
        for run in runs.iter() {
            let glyph_decoration_changed = if let Some(last_run) = last_run
                && last_run.color == run.color
                && last_run.underline == run.underline
                && last_run.strikethrough == run.strikethrough
            // we do not consider differing background color relevant, as it does not affect glyphs
            // && last_run.background_color == run.background_color
            {
                false
            } else {
                last_run = Some(run);
                true
            };

            let font_id = self.resolve_font(&run.font);
            font_runs.push(text, run_start, run.len, font_id, glyph_decoration_changed);
            run_start += run.len;
        }

        font_runs.finish()
    }

    /// Returns the shaped layout width of for the given character, in the given font and size.
    pub fn layout_width(&self, font_id: FontId, font_size: Pixels, ch: char) -> Pixels {
        let mut buffer = [0; 4];
        let buffer: &_ = ch.encode_utf8(&mut buffer);
        self.line_layout_cache
            .layout_line(
                buffer,
                font_size,
                &[FontRun {
                    len: buffer.len(),
                    font_id,
                }],
                None,
            )
            .width
    }

    /// Returns the shaped layout width of an `em`.
    pub fn em_layout_width(&self, font_id: FontId, font_size: Pixels) -> Pixels {
        self.layout_width(font_id, font_size, 'm')
    }
}

struct FontRunBuilder<'a> {
    text_system: &'a WindowTextSystem,
    font_runs: Vec<FontRun>,
    last_policy: Option<(FontId, RunMergePolicy)>,
}

impl<'a> FontRunBuilder<'a> {
    fn new(text_system: &'a WindowTextSystem) -> Self {
        let mut font_runs = text_system.font_runs_buffer.take();
        font_runs.clear();
        Self {
            text_system,
            font_runs,
            last_policy: None,
        }
    }

    fn clear(&mut self) {
        self.font_runs.clear();
    }

    fn as_slice(&self) -> &[FontRun] {
        &self.font_runs
    }

    fn push(
        &mut self,
        text: &str,
        run_start: usize,
        run_len: usize,
        font_id: FontId,
        glyph_decoration_changed: bool,
    ) {
        if self
            .font_runs
            .last()
            .is_some_and(|font_run| font_run.font_id == font_id)
            && (!glyph_decoration_changed
                || self.can_merge_decoration_boundary(text, run_start, font_id))
            && let Some(font_run) = self.font_runs.last_mut()
        {
            font_run.len += run_len;
        } else {
            self.font_runs.push(FontRun {
                len: run_len,
                font_id,
            });
        }
    }

    fn can_merge_decoration_boundary(
        &mut self,
        text: &str,
        offset: usize,
        font_id: FontId,
    ) -> bool {
        if !is_printable_ascii_boundary(text, offset) {
            return false;
        }
        let policy = match &mut self.last_policy {
            Some((last_font_id, policy)) if *last_font_id == font_id => policy,
            slot => {
                let policy = self.text_system.text_system.run_merge_policy(font_id);
                &slot.insert((font_id, policy)).1
            }
        };
        can_merge_runs_at(text, offset, policy)
    }

    fn finish(self) -> Vec<FontRun> {
        self.font_runs
    }
}

fn compute_run_merge_policy(
    platform_text_system: &dyn PlatformTextSystem,
    font_id: FontId,
) -> RunMergePolicy {
    match analyze_font_ascii_pairs(platform_text_system, font_id) {
        Some(pairs) => RunMergePolicy::ExactAsciiPairs(pairs),
        None => RunMergePolicy::None,
    }
}

/// Parses the font's OpenType `GSUB`/`GDEF` and Apple AAT `morx` substitution tables via
/// `ttf-parser` to build an exact 95x95 bit matrix of printable ASCII pairs `(before, after)`
/// that can interact across a run boundary in a multi-glyph substitution rule.
///
/// Positioning tables (`GPOS`, `kern`, `kerx`) are intentionally ignored so kerning works
/// naturally across color changes without text jitter. Returns `None` when the platform does not
/// expose font tables, when the font carries legacy `mort`, Graphite `Silf`, or unsupported
/// `morx` tables, or when any substitution table cannot be parsed completely.
fn analyze_font_ascii_pairs(
    platform_text_system: &dyn PlatformTextSystem,
    font_id: FontId,
) -> Option<Arc<[u128; ASCII_PRINTABLE_COUNT]>> {
    if platform_text_system.font_table(font_id, b"mort").is_some()
        || platform_text_system.font_table(font_id, b"Silf").is_some()
    {
        return None;
    }

    let head = platform_text_system.font_table(font_id, b"head")?;
    let hhea = platform_text_system.font_table(font_id, b"hhea")?;
    let maxp = platform_text_system.font_table(font_id, b"maxp")?;
    let cmap = platform_text_system.font_table(font_id, b"cmap")?;
    let gdef = platform_text_system.font_table(font_id, b"GDEF");
    let gsub = platform_text_system.font_table(font_id, b"GSUB");
    let morx = platform_text_system.font_table(font_id, b"morx");

    let morx_chain_counts = match morx.as_deref() {
        Some(morx_bytes) => Some(parse_morx_v2_chain_subtable_counts(morx_bytes)?),
        None => None,
    };

    let raw_tables = ttf_parser::RawFaceTables {
        head: &head,
        hhea: &hhea,
        maxp: &maxp,
        cmap: Some(&cmap),
        gdef: gdef.as_deref(),
        gsub: gsub.as_deref(),
        morx: morx.as_deref(),
        ..Default::default()
    };
    let face = ttf_parser::Face::from_raw_tables(raw_tables).ok()?;
    let tables = face.tables();
    if tables.cmap.is_none()
        || (gdef.is_some() && tables.gdef.is_none())
        || (gsub.is_some() && tables.gsub.is_none())
        || (morx.is_some() && tables.morx.is_none())
    {
        return None;
    }

    analyze_face_ascii_pairs(&face, morx_chain_counts.as_deref()).map(Arc::new)
}

/// Validates that a raw `morx` table uses version 2 (the version `ttf-parser` fully supports)
/// and extracts each chain's declared subtable count so we can reject silently truncated parses.
fn parse_morx_v2_chain_subtable_counts(data: &[u8]) -> Option<Vec<u32>> {
    if data.len() < 8 {
        return None;
    }
    let version = u16::from_be_bytes([data[0], data[1]]);
    if version != 2 {
        return None;
    }
    let chain_count = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let mut counts = Vec::with_capacity(chain_count.min(32));
    let mut offset = 8usize;
    for _ in 0..chain_count {
        let header = data.get(offset..offset.checked_add(16)?)?;
        let chain_len = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let subtables_count = u32::from_be_bytes([header[12], header[13], header[14], header[15]]);
        if chain_len < 16 {
            return None;
        }
        offset = offset.checked_add(chain_len)?;
        if offset > data.len() {
            return None;
        }
        counts.push(subtables_count);
    }
    Some(counts)
}

fn analyze_face_ascii_pairs(
    face: &ttf_parser::Face<'_>,
    morx_chain_counts: Option<&[u32]>,
) -> Option<[u128; ASCII_PRINTABLE_COUNT]> {
    let tables = face.tables();
    let mut analyzer = SubstitutionPairAnalyzer::new(face);

    if let Some(gsub) = tables.gsub {
        analyzer.propagate_gsub_closure(gsub)?;
        analyzer.record_gsub_pairs(gsub, tables.gdef)?;
    }

    if let Some(ref morx) = tables.morx {
        let expected_counts = morx_chain_counts?;
        analyzer.analyze_morx(morx, expected_counts)?;
    }

    Some(analyzer.pairs)
}

struct SubstitutionPairAnalyzer {
    glyph_to_ascii: FxHashMap<ttf_parser::GlyphId, u128>,
    pairs: [u128; ASCII_PRINTABLE_COUNT],
}

impl SubstitutionPairAnalyzer {
    fn new(face: &ttf_parser::Face<'_>) -> Self {
        let mut glyph_to_ascii: FxHashMap<ttf_parser::GlyphId, u128> = FxHashMap::default();
        let mut missing_mask = 0u128;
        for byte in ASCII_PRINTABLE_START..=ASCII_PRINTABLE_END {
            let bit = 1u128 << (byte - ASCII_PRINTABLE_START);
            if let Some(glyph_id) = face.glyph_index(byte as char)
                && glyph_id.0 != 0
            {
                *glyph_to_ascii.entry(glyph_id).or_insert(0) |= bit;
            } else {
                missing_mask |= bit;
            }
        }
        let mut analyzer = Self {
            glyph_to_ascii,
            pairs: [0; ASCII_PRINTABLE_COUNT],
        };
        // Characters missing from `cmap` trigger OS font fallback at runtime, so keep their
        // boundaries split.
        if missing_mask != 0 {
            analyzer.record_pair(missing_mask, ALL_PRINTABLE_ASCII_MASK, 0);
            analyzer.record_pair(ALL_PRINTABLE_ASCII_MASK, missing_mask, 0);
        }
        analyzer
    }

    fn glyph_mask(&self, glyph: ttf_parser::GlyphId) -> u128 {
        self.glyph_to_ascii.get(&glyph).copied().unwrap_or(0)
    }

    fn lookup_skipped(
        &self,
        flags: ttf_parser::opentype_layout::LookupFlags,
        gdef: Option<ttf_parser::gdef::Table<'_>>,
    ) -> u128 {
        let mark_filtered = flags.ignore_marks()
            || flags.mark_attachment_type() != 0
            || flags.use_mark_filtering_set();
        if !flags.ignore_base_glyphs() && !flags.ignore_ligatures() && !mark_filtered {
            return 0;
        }
        let Some(gdef) = gdef else {
            return if flags.ignore_base_glyphs() || flags.ignore_ligatures() {
                ALL_PRINTABLE_ASCII_MASK
            } else {
                0
            };
        };
        self.glyph_to_ascii
            .iter()
            .fold(0u128, |skipped, (&glyph, &mask)| {
                let is_skipped = match gdef.glyph_class(glyph) {
                    Some(ttf_parser::gdef::GlyphClass::Base) | None => flags.ignore_base_glyphs(),
                    Some(ttf_parser::gdef::GlyphClass::Ligature) => flags.ignore_ligatures(),
                    Some(ttf_parser::gdef::GlyphClass::Mark) => mark_filtered,
                    Some(ttf_parser::gdef::GlyphClass::Component) => false,
                };
                if is_skipped { skipped | mask } else { skipped }
            })
    }

    fn coverage_mask(&self, coverage: ttf_parser::opentype_layout::Coverage<'_>) -> u128 {
        self.glyph_to_ascii
            .iter()
            .fold(0u128, |mask, (&glyph, &bits)| {
                if coverage.get(glyph).is_some() {
                    mask | bits
                } else {
                    mask
                }
            })
    }

    fn class_mask(
        &self,
        classes: ttf_parser::opentype_layout::ClassDefinition<'_>,
        target: u16,
    ) -> u128 {
        self.glyph_to_ascii
            .iter()
            .fold(0u128, |mask, (&glyph, &bits)| {
                if classes.get(glyph) == target {
                    mask | bits
                } else {
                    mask
                }
            })
    }

    fn propagate(&mut self, destination: ttf_parser::GlyphId, mask: u128) -> bool {
        if mask == 0 {
            return false;
        }
        let entry = self.glyph_to_ascii.entry(destination).or_insert(0);
        let updated = *entry | mask;
        if updated != *entry {
            *entry = updated;
            true
        } else {
            false
        }
    }

    fn propagate_gsub_closure(
        &mut self,
        gsub: ttf_parser::opentype_layout::LayoutTable<'_>,
    ) -> Option<()> {
        use ttf_parser::{GlyphId, gsub::*};

        let mut snapshot = Vec::new();
        for _ in 0..64 {
            let mut changed = false;
            snapshot.clear();
            snapshot.extend(
                self.glyph_to_ascii
                    .iter()
                    .map(|(&glyph, &mask)| (glyph, mask)),
            );
            for lookup_index in 0..gsub.lookups.len() {
                let lookup = gsub.lookups.get(lookup_index)?;
                for subtable_index in 0..lookup.subtables.len() {
                    let subtable = lookup
                        .subtables
                        .get::<SubstitutionSubtable>(subtable_index)?;
                    match subtable {
                        SubstitutionSubtable::Single(single) => match single {
                            SingleSubstitution::Format1 { coverage, delta } => {
                                for &(glyph, mask) in &snapshot {
                                    if coverage.get(glyph).is_some() {
                                        let destination =
                                            GlyphId(glyph.0.wrapping_add(delta as u16));
                                        changed |= self.propagate(destination, mask);
                                    }
                                }
                            }
                            SingleSubstitution::Format2 {
                                coverage,
                                substitutes,
                            } => {
                                for &(glyph, mask) in &snapshot {
                                    if let Some(index) = coverage.get(glyph) {
                                        let destination = substitutes.get(index)?;
                                        changed |= self.propagate(destination, mask);
                                    }
                                }
                            }
                        },
                        SubstitutionSubtable::Multiple(multiple) => {
                            for &(glyph, mask) in &snapshot {
                                if let Some(index) = multiple.coverage.get(glyph) {
                                    let sequence = multiple.sequences.get(index)?;
                                    for destination in sequence.substitutes {
                                        changed |= self.propagate(destination, mask);
                                    }
                                }
                            }
                        }
                        SubstitutionSubtable::Alternate(alternate) => {
                            for &(glyph, mask) in &snapshot {
                                if let Some(index) = alternate.coverage.get(glyph) {
                                    let set = alternate.alternate_sets.get(index)?;
                                    for destination in set.alternates {
                                        changed |= self.propagate(destination, mask);
                                    }
                                }
                            }
                        }
                        SubstitutionSubtable::Ligature(subtable) => {
                            let mut first_masks: FxHashMap<u16, u128> = FxHashMap::default();
                            for &(glyph, mask) in &snapshot {
                                if let Some(index) = subtable.coverage.get(glyph) {
                                    subtable.ligature_sets.get(index)?;
                                    *first_masks.entry(index).or_insert(0) |= mask;
                                }
                            }
                            for set_index in 0..subtable.ligature_sets.len() {
                                let set = subtable.ligature_sets.get(set_index)?;
                                let first = first_masks.get(&set_index).copied().unwrap_or(0);
                                for ligature_index in 0..set.len() {
                                    let ligature = set.get(ligature_index)?;
                                    let combined = ligature
                                        .components
                                        .into_iter()
                                        .fold(first, |acc, component| {
                                            acc | self.glyph_mask(component)
                                        });
                                    changed |= self.propagate(ligature.glyph, combined);
                                }
                            }
                        }
                        SubstitutionSubtable::ReverseChainSingle(reverse) => {
                            for &(glyph, mask) in &snapshot {
                                if let Some(index) = reverse.coverage.get(glyph) {
                                    let destination = reverse.substitutes.get(index)?;
                                    changed |= self.propagate(destination, mask);
                                }
                            }
                        }
                        SubstitutionSubtable::Context(_)
                        | SubstitutionSubtable::ChainContext(_) => {}
                    }
                }
            }
            if !changed {
                return Some(());
            }
        }
        None
    }

    fn record_gsub_pairs(
        &mut self,
        gsub: ttf_parser::opentype_layout::LayoutTable<'_>,
        gdef: Option<ttf_parser::gdef::Table<'_>>,
    ) -> Option<()> {
        use ttf_parser::gsub::SubstitutionSubtable;

        for lookup_index in 0..gsub.lookups.len() {
            let lookup = gsub.lookups.get(lookup_index)?;
            let skipped = self.lookup_skipped(lookup.flags, gdef);
            for subtable_index in 0..lookup.subtables.len() {
                let subtable = lookup
                    .subtables
                    .get::<SubstitutionSubtable>(subtable_index)?;
                match subtable {
                    SubstitutionSubtable::Single(_)
                    | SubstitutionSubtable::Multiple(_)
                    | SubstitutionSubtable::Alternate(_) => {}
                    SubstitutionSubtable::Ligature(subtable) => {
                        let mut entries = Vec::new();
                        for (&glyph, &mask) in &self.glyph_to_ascii {
                            if let Some(index) = subtable.coverage.get(glyph) {
                                entries.push((mask, subtable.ligature_sets.get(index)?));
                            }
                        }
                        for (first_mask, set) in entries {
                            for ligature_index in 0..set.len() {
                                let ligature = set.get(ligature_index)?;
                                let mut sequence = vec![first_mask];
                                sequence.extend(
                                    ligature
                                        .components
                                        .into_iter()
                                        .map(|component| self.glyph_mask(component)),
                                );
                                self.record_sequence(&sequence, skipped);
                            }
                        }
                    }
                    SubstitutionSubtable::Context(context) => {
                        self.record_context(context, skipped)?;
                    }
                    SubstitutionSubtable::ChainContext(context) => {
                        self.record_chained_context(context, skipped)?;
                    }
                    SubstitutionSubtable::ReverseChainSingle(reverse) => {
                        let mut sequence = Vec::with_capacity(
                            usize::from(reverse.backtrack_coverages.len())
                                + 1
                                + usize::from(reverse.lookahead_coverages.len()),
                        );
                        for index in 0..reverse.backtrack_coverages.len() {
                            let coverage = reverse.backtrack_coverages.get(index)?;
                            sequence.push(self.coverage_mask(coverage));
                        }
                        sequence.reverse();
                        sequence.push(self.coverage_mask(reverse.coverage));
                        for index in 0..reverse.lookahead_coverages.len() {
                            let coverage = reverse.lookahead_coverages.get(index)?;
                            sequence.push(self.coverage_mask(coverage));
                        }
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
        }
        Some(())
    }

    fn mark_raw_pair(&mut self, left: u128, right: u128) {
        let right = right & ALL_PRINTABLE_ASCII_MASK;
        if right == 0 {
            return;
        }
        let mut remaining = left & ALL_PRINTABLE_ASCII_MASK;
        while remaining != 0 {
            self.pairs[remaining.trailing_zeros() as usize] |= right;
            remaining &= remaining - 1;
        }
    }

    fn record_pair(&mut self, left: u128, right: u128, skipped: u128) {
        self.mark_raw_pair(left, right);
        if skipped != 0 && left != 0 && right != 0 {
            self.mark_raw_pair(left, skipped);
            self.mark_raw_pair(skipped, right);
            self.mark_raw_pair(skipped, skipped);
        }
    }

    fn record_sequence(&mut self, sequence: &[u128], skipped: u128) {
        for window in sequence.windows(2) {
            self.record_pair(window[0], window[1], skipped);
        }
    }

    fn record_ordered_pair(&mut self, previous: u128, next: u128, is_backwards: bool) {
        if is_backwards {
            self.mark_raw_pair(next, previous);
        } else {
            self.mark_raw_pair(previous, next);
        }
    }

    fn record_context(
        &mut self,
        context: ttf_parser::opentype_layout::ContextLookup<'_>,
        skipped: u128,
    ) -> Option<()> {
        use ttf_parser::{GlyphId, opentype_layout::ContextLookup};

        match context {
            ContextLookup::Format1 { coverage, sets } => {
                let mut entries = Vec::new();
                for (&glyph, &mask) in &self.glyph_to_ascii {
                    if let Some(index) = coverage.get(glyph) {
                        entries.push((mask, sets.get(index)?));
                    }
                }
                for (first_mask, set) in entries {
                    for rule_index in 0..set.len() {
                        let rule = set.get(rule_index)?;
                        let mut sequence = vec![first_mask];
                        sequence.extend(
                            rule.input
                                .into_iter()
                                .map(|glyph| self.glyph_mask(GlyphId(glyph))),
                        );
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
            ContextLookup::Format2 {
                coverage,
                classes,
                sets,
            } => {
                // Index explicitly instead of `sets.into_iter()`: OpenType class 0 (and any unused
                // class) uses a NULL offset, which causes `LazyOffsetArray16`'s iterator to stop.
                let coverage_mask = self.coverage_mask(coverage);
                for first_class in 0..sets.len() {
                    let Some(set) = sets.get(first_class) else {
                        continue;
                    };
                    let first_mask = coverage_mask & self.class_mask(classes, first_class);
                    if first_mask == 0 {
                        continue;
                    }
                    for rule_index in 0..set.len() {
                        let rule = set.get(rule_index)?;
                        let mut sequence = vec![first_mask];
                        sequence.extend(
                            rule.input
                                .into_iter()
                                .map(|class| self.class_mask(classes, class)),
                        );
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
            ContextLookup::Format3 {
                coverage,
                coverages,
                ..
            } => {
                let mut sequence = Vec::with_capacity(1 + usize::from(coverages.len()));
                sequence.push(self.coverage_mask(coverage));
                for index in 0..coverages.len() {
                    let cov = coverages.get(index)?;
                    sequence.push(self.coverage_mask(cov));
                }
                self.record_sequence(&sequence, skipped);
            }
        }
        Some(())
    }

    fn record_chained_context(
        &mut self,
        chained: ttf_parser::opentype_layout::ChainedContextLookup<'_>,
        skipped: u128,
    ) -> Option<()> {
        use ttf_parser::{GlyphId, opentype_layout::ChainedContextLookup};

        match chained {
            ChainedContextLookup::Format1 { coverage, sets } => {
                let mut entries = Vec::new();
                for (&glyph, &mask) in &self.glyph_to_ascii {
                    if let Some(index) = coverage.get(glyph) {
                        entries.push((mask, sets.get(index)?));
                    }
                }
                for (first_mask, set) in entries {
                    for rule_index in 0..set.len() {
                        let rule = set.get(rule_index)?;
                        let mut sequence: Vec<_> = rule
                            .backtrack
                            .into_iter()
                            .map(|glyph| self.glyph_mask(GlyphId(glyph)))
                            .collect();
                        sequence.reverse();
                        sequence.push(first_mask);
                        sequence.extend(
                            rule.input
                                .into_iter()
                                .map(|glyph| self.glyph_mask(GlyphId(glyph))),
                        );
                        sequence.extend(
                            rule.lookahead
                                .into_iter()
                                .map(|glyph| self.glyph_mask(GlyphId(glyph))),
                        );
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
            ChainedContextLookup::Format2 {
                coverage,
                backtrack_classes,
                input_classes,
                lookahead_classes,
                sets,
            } => {
                // Index explicitly so NULL class-set offsets (commonly class 0) do not terminate
                // iteration early in `LazyOffsetArray16::into_iter()`.
                let coverage_mask = self.coverage_mask(coverage);
                for first_class in 0..sets.len() {
                    let Some(set) = sets.get(first_class) else {
                        continue;
                    };
                    let first_mask = coverage_mask & self.class_mask(input_classes, first_class);
                    if first_mask == 0 {
                        continue;
                    }
                    for rule_index in 0..set.len() {
                        let rule = set.get(rule_index)?;
                        let mut sequence: Vec<_> = rule
                            .backtrack
                            .into_iter()
                            .map(|class| self.class_mask(backtrack_classes, class))
                            .collect();
                        sequence.reverse();
                        sequence.push(first_mask);
                        sequence.extend(
                            rule.input
                                .into_iter()
                                .map(|class| self.class_mask(input_classes, class)),
                        );
                        sequence.extend(
                            rule.lookahead
                                .into_iter()
                                .map(|class| self.class_mask(lookahead_classes, class)),
                        );
                        self.record_sequence(&sequence, skipped);
                    }
                }
            }
            ChainedContextLookup::Format3 {
                coverage,
                backtrack_coverages,
                input_coverages,
                lookahead_coverages,
                ..
            } => {
                let mut sequence = Vec::with_capacity(
                    usize::from(backtrack_coverages.len())
                        + 1
                        + usize::from(input_coverages.len())
                        + usize::from(lookahead_coverages.len()),
                );
                for index in 0..backtrack_coverages.len() {
                    let cov = backtrack_coverages.get(index)?;
                    sequence.push(self.coverage_mask(cov));
                }
                sequence.reverse();
                sequence.push(self.coverage_mask(coverage));
                for index in 0..input_coverages.len() {
                    let cov = input_coverages.get(index)?;
                    sequence.push(self.coverage_mask(cov));
                }
                for index in 0..lookahead_coverages.len() {
                    let cov = lookahead_coverages.get(index)?;
                    sequence.push(self.coverage_mask(cov));
                }
                self.record_sequence(&sequence, skipped);
            }
        }
        Some(())
    }

    fn analyze_morx(
        &mut self,
        morx: &ttf_parser::morx::Table<'_>,
        expected_chain_counts: &[u32],
    ) -> Option<()> {
        use ttf_parser::{GlyphId, morx::SubtableKind};

        let mut chains_seen = 0usize;
        for chain in morx.chains {
            let expected_subtables = *expected_chain_counts.get(chains_seen)?;
            chains_seen += 1;

            let mut subtables_seen = 0u32;
            for subtable in chain.subtables {
                subtables_seen += 1;
                if subtable.coverage.is_vertical() && !subtable.coverage.is_all_directions() {
                    continue;
                }
                let is_backwards = subtable.coverage.is_backwards();
                match subtable.kind {
                    SubtableKind::NonContextual(lookup) => {
                        let snapshot: Vec<_> = self
                            .glyph_to_ascii
                            .iter()
                            .map(|(&glyph, &mask)| (glyph, mask))
                            .collect();
                        for (glyph, mask) in snapshot {
                            if let Some(destination) = lookup.value(glyph)
                                && destination != 0xFFFF
                            {
                                self.propagate(GlyphId(destination), mask);
                            }
                        }
                    }
                    SubtableKind::Rearrangement(table) => {
                        const MARK_FIRST: u16 = 0x8000;
                        const MARK_LAST: u16 = 0x2000;
                        const VERB: u16 = 0x000F;
                        self.analyze_morx_state_table(
                            &table,
                            is_backwards,
                            |_, _| true,
                            |entry| entry.flags & MARK_FIRST != 0,
                            |entry, has_mark| {
                                entry.flags & VERB != 0
                                    || (has_mark && entry.flags & MARK_LAST != 0)
                            },
                            |entry| entry.flags & (MARK_LAST | VERB) != 0,
                            |_, _, _, _| Some(()),
                        )?;
                    }
                    SubtableKind::Contextual(subtable) => {
                        const SET_MARK: u16 = 0x8000;
                        let mut current_lookups: FxHashMap<u16, Vec<(u16, u128)>> =
                            FxHashMap::default();
                        let mut mark_lookups: FxHashSet<u16> = FxHashSet::default();
                        self.analyze_morx_state_table(
                            &subtable.state,
                            is_backwards,
                            |left, right| {
                                left.mark_index == right.mark_index
                                    && left.current_index == right.current_index
                            },
                            |entry| entry.flags & SET_MARK != 0,
                            |entry, has_mark| {
                                (has_mark && entry.extra.mark_index != 0xFFFF)
                                    || entry.extra.current_index != 0xFFFF
                            },
                            |entry| entry.extra.mark_index != 0xFFFF,
                            |entry, class_id, mask, is_end_of_text| {
                                if entry.extra.mark_index != 0xFFFF {
                                    mark_lookups.insert(entry.extra.mark_index);
                                }
                                if !is_end_of_text && entry.extra.current_index != 0xFFFF {
                                    current_lookups
                                        .entry(entry.extra.current_index)
                                        .or_default()
                                        .push((class_id, mask));
                                }
                                Some(())
                            },
                        )?;
                        let snapshot: Vec<_> = self
                            .glyph_to_ascii
                            .iter()
                            .map(|(&glyph, &mask)| (glyph, mask))
                            .collect();
                        for (lookup_index, _) in current_lookups {
                            let lookup = subtable.lookup(u32::from(lookup_index))?;
                            for &(glyph, mask) in &snapshot {
                                if let Some(destination) = lookup.value(glyph)
                                    && destination != 0xFFFF
                                {
                                    self.propagate(GlyphId(destination), mask);
                                }
                            }
                        }
                        for lookup_index in mark_lookups {
                            let lookup = subtable.lookup(u32::from(lookup_index))?;
                            for &(glyph, mask) in &snapshot {
                                if let Some(destination) = lookup.value(glyph)
                                    && destination != 0xFFFF
                                {
                                    self.propagate(GlyphId(destination), mask);
                                }
                            }
                        }
                    }
                    SubtableKind::Ligature(subtable) => {
                        const SET_COMPONENT: u16 = 0x8000;
                        const PERFORM_ACTION: u16 = 0x2000;
                        let mut pushed_classes: FxHashSet<u16> = FxHashSet::default();
                        let mut action_entries: Vec<(u16, u16, bool)> = Vec::new();
                        self.analyze_morx_state_table(
                            &subtable.state,
                            is_backwards,
                            |left, right| left == right,
                            |entry| entry.flags & SET_COMPONENT != 0,
                            |entry, has_mark| has_mark && entry.flags & PERFORM_ACTION != 0,
                            |entry| entry.flags & PERFORM_ACTION != 0,
                            |entry, class_id, _, is_end_of_text| {
                                if !is_end_of_text && entry.flags & SET_COMPONENT != 0 {
                                    pushed_classes.insert(class_id);
                                }
                                if entry.flags & PERFORM_ACTION != 0 {
                                    action_entries.push((
                                        entry.extra,
                                        class_id,
                                        !is_end_of_text && entry.flags & SET_COMPONENT != 0,
                                    ));
                                }
                                Some(())
                            },
                        )?;
                        self.propagate_morx_ligature_outputs(
                            &subtable,
                            &pushed_classes,
                            &action_entries,
                        );
                    }
                    SubtableKind::Insertion(subtable) => {
                        const SET_MARK: u16 = 0x8000;
                        const CURRENT_INSERT_COUNT_MASK: u16 = 0x03E0;
                        const MARKED_INSERT_COUNT_MASK: u16 = 0x001F;
                        let mut insertions: Vec<(u16, u16, u128)> = Vec::new();
                        self.analyze_morx_state_table(
                            &subtable.state,
                            is_backwards,
                            |left, right| {
                                left.current_insert_index == right.current_insert_index
                                    && left.marked_insert_index == right.marked_insert_index
                            },
                            |entry| entry.flags & SET_MARK != 0,
                            |entry, has_mark| {
                                (has_mark && entry.extra.marked_insert_index != 0xFFFF)
                                    || entry.extra.current_insert_index != 0xFFFF
                            },
                            |entry| entry.extra.marked_insert_index != 0xFFFF,
                            |entry, _, mask, _| {
                                if entry.extra.current_insert_index != 0xFFFF {
                                    let count = (entry.flags & CURRENT_INSERT_COUNT_MASK) >> 5;
                                    insertions.push((
                                        entry.extra.current_insert_index,
                                        count,
                                        mask,
                                    ));
                                }
                                if entry.extra.marked_insert_index != 0xFFFF {
                                    let count = entry.flags & MARKED_INSERT_COUNT_MASK;
                                    insertions.push((
                                        entry.extra.marked_insert_index,
                                        count,
                                        ALL_PRINTABLE_ASCII_MASK,
                                    ));
                                }
                                Some(())
                            },
                        )?;
                        for (start_index, count, mask) in insertions {
                            for offset in 0..count {
                                if let Some(glyph) = subtable
                                    .glyphs
                                    .get(u32::from(start_index) + u32::from(offset))
                                {
                                    self.propagate(glyph, mask);
                                }
                            }
                        }
                    }
                }
            }
            if subtables_seen != expected_subtables {
                return None;
            }
        }
        if chains_seen != expected_chain_counts.len() {
            return None;
        }
        Some(())
    }

    /// Abstractly interprets an Apple AAT `morx` extended state table starting from `START_OF_TEXT`
    /// (state 0) over all glyph classes reachable from printable ASCII.
    ///
    /// A boundary `before | after` is safe to merge only when `before` leaves the machine in the
    /// clean idle state `(0, false)`, or when `after` transitions back to idle with the exact same
    /// no-op behavior as starting fresh from state 0 (and `END_OF_TEXT` has no pending action).
    fn analyze_morx_state_table<T: ttf_parser::FromData + Copy>(
        &mut self,
        table: &ttf_parser::apple_layout::ExtendedStateTable<'_, T>,
        is_backwards: bool,
        extra_eq: impl Fn(T, T) -> bool,
        sets_mark: impl Fn(ttf_parser::apple_layout::GenericStateEntry<T>) -> bool,
        has_action: impl Fn(ttf_parser::apple_layout::GenericStateEntry<T>, bool) -> bool,
        reads_mark: impl Fn(ttf_parser::apple_layout::GenericStateEntry<T>) -> bool,
        mut on_entry: impl FnMut(
            ttf_parser::apple_layout::GenericStateEntry<T>,
            u16,
            u128,
            bool,
        ) -> Option<()>,
    ) -> Option<()> {
        const END_OF_TEXT_CLASS: u16 = 0;
        const OUT_OF_BOUNDS_CLASS: u16 = 1;
        const DONT_ADVANCE: u16 = 0x4000;
        const MAX_DONT_ADVANCE_STEPS: usize = 16;

        let mut class_masks: FxHashMap<u16, u128> = FxHashMap::default();
        for (&glyph, &mask) in &self.glyph_to_ascii {
            let class_id = table.class(glyph).unwrap_or(OUT_OF_BOUNDS_CLASS);
            *class_masks.entry(class_id).or_insert(0) |= mask;
        }
        let classes: Vec<(u16, u128)> = class_masks.into_iter().collect();

        // Check whether returning to state 0 without setting a mark could still allow a later
        // transition to read an older mark.
        let mut zero_preserves_mark = reads_mark(table.entry(0, END_OF_TEXT_CLASS)?);
        let mut idle_entries: FxHashMap<u16, ttf_parser::apple_layout::GenericStateEntry<T>> =
            FxHashMap::default();
        for &(class_id, _) in &classes {
            let entry = table.entry(0, class_id)?;
            if reads_mark(entry) || (entry.new_state != 0 && !sets_mark(entry)) {
                zero_preserves_mark = true;
            }
            idle_entries.insert(class_id, entry);
        }

        let step_transition = |start_state: u16,
                               start_marked: bool,
                               class_id: u16,
                               mask: u128,
                               on_entry: &mut dyn FnMut(
            ttf_parser::apple_layout::GenericStateEntry<T>,
            u16,
            u128,
            bool,
        ) -> Option<()>|
         -> Option<(
            u16,
            bool,
            bool,
            ttf_parser::apple_layout::GenericStateEntry<T>,
        )> {
            let first_entry = table.entry(start_state, class_id)?;
            let mut current_state = start_state;
            let mut current_marked = start_marked;
            let mut any_action = false;

            for _ in 0..MAX_DONT_ADVANCE_STEPS {
                let entry = table.entry(current_state, class_id)?;
                let entry_sets_mark = sets_mark(entry);
                let next_marked = if entry_sets_mark {
                    true
                } else if entry.new_state == 0 && !zero_preserves_mark {
                    false
                } else {
                    current_marked
                };
                if has_action(entry, next_marked) {
                    any_action = true;
                }
                on_entry(entry, class_id, mask, false)?;
                current_state = entry.new_state;
                current_marked = next_marked;
                if entry.flags & DONT_ADVANCE == 0 {
                    return Some((current_state, current_marked, any_action, first_entry));
                }
            }
            None
        };

        let mut state_masks: FxHashMap<(u16, bool), u128> = FxHashMap::default();
        let mut worklist: VecDeque<(u16, bool)> = VecDeque::new();
        let enqueue = |state_masks: &mut FxHashMap<(u16, bool), u128>,
                       worklist: &mut VecDeque<(u16, bool)>,
                       state: u16,
                       has_mark: bool,
                       mask: u128| {
            if (state == 0 && !has_mark) || mask == 0 {
                return;
            }
            let entry = state_masks.entry((state, has_mark)).or_insert(0);
            let updated = *entry | mask;
            if updated != *entry {
                *entry = updated;
                worklist.push_back((state, has_mark));
            }
        };

        for &(class_id, mask) in &classes {
            let (next_state, next_marked, _, _) =
                step_transition(0, false, class_id, mask, &mut on_entry)?;
            enqueue(
                &mut state_masks,
                &mut worklist,
                next_state,
                next_marked,
                mask,
            );
        }

        let mut iterations = 0usize;
        while let Some((state, has_mark)) = worklist.pop_front() {
            iterations += 1;
            if iterations > 4096 {
                return None;
            }
            let Some(&previous_mask) = state_masks.get(&(state, has_mark)) else {
                continue;
            };

            let end_of_text_entry = table.entry(state, END_OF_TEXT_CLASS)?;
            on_entry(end_of_text_entry, END_OF_TEXT_CLASS, previous_mask, true)?;
            if has_action(end_of_text_entry, has_mark) {
                self.record_ordered_pair(previous_mask, ALL_PRINTABLE_ASCII_MASK, is_backwards);
            }

            for &(class_id, next_mask) in &classes {
                let (next_state, next_marked, any_action, first_entry) =
                    step_transition(state, has_mark, class_id, next_mask, &mut on_entry)?;
                // AAT state tables abort a partial match by jumping to state 0 with `DONT_ADVANCE`
                // and no action, replaying the current glyph from clean idle state 0.
                let is_pure_reset_replay = first_entry.new_state == 0
                    && !zero_preserves_mark
                    && first_entry.flags == DONT_ADVANCE
                    && !sets_mark(first_entry)
                    && !has_action(first_entry, has_mark);
                if !is_pure_reset_replay {
                    let idle_entry = idle_entries[&class_id];
                    let differs_from_idle = first_entry.new_state != idle_entry.new_state
                        || first_entry.flags != idle_entry.flags
                        || !extra_eq(first_entry.extra, idle_entry.extra);
                    let carries_previous_state =
                        (next_state != 0 || next_marked) && !sets_mark(first_entry);
                    if any_action || differs_from_idle || carries_previous_state {
                        self.record_ordered_pair(previous_mask, next_mask, is_backwards);
                    }
                }
                enqueue(
                    &mut state_masks,
                    &mut worklist,
                    next_state,
                    next_marked,
                    next_mask,
                );
            }
        }

        Some(())
    }

    fn propagate_morx_ligature_outputs(
        &mut self,
        subtable: &ttf_parser::morx::LigatureSubtable<'_>,
        pushed_classes: &FxHashSet<u16>,
        action_entries: &[(u16, u16, bool)],
    ) {
        const OUT_OF_BOUNDS_CLASS: u16 = 1;
        const LIG_ACTION_LAST: u32 = 0x8000_0000;
        const LIG_ACTION_STORE: u32 = 0x4000_0000;
        const LIG_ACTION_OFFSET: u32 = 0x3FFF_FFFF;

        if action_entries.is_empty() {
            return;
        }

        let mut glyphs_by_class: FxHashMap<u16, Vec<(ttf_parser::GlyphId, u128)>> =
            FxHashMap::default();
        let mut pushed_glyphs: Vec<(ttf_parser::GlyphId, u128)> = Vec::new();
        for (&glyph, &mask) in &self.glyph_to_ascii {
            let class_id = subtable.state.class(glyph).unwrap_or(OUT_OF_BOUNDS_CLASS);
            glyphs_by_class
                .entry(class_id)
                .or_default()
                .push((glyph, mask));
            if pushed_classes.contains(&class_id) {
                pushed_glyphs.push((glyph, mask));
            }
        }

        for &(action_start, trigger_class, trigger_pushes) in action_entries {
            let mut sums: FxHashMap<u16, u128> = FxHashMap::default();
            sums.insert(0, 0);

            for step in 0..8u32 {
                let Some(action) = subtable
                    .ligature_actions
                    .get(u32::from(action_start) + step)
                else {
                    break;
                };
                // Sign-extend the 30-bit component table offset.
                let offset = (((action & LIG_ACTION_OFFSET) as i32) << 2) >> 2;
                let candidates = if step == 0 && trigger_pushes {
                    glyphs_by_class
                        .get(&trigger_class)
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                } else {
                    pushed_glyphs.as_slice()
                };

                let mut next_sums: FxHashMap<u16, u128> = FxHashMap::default();
                for &(glyph, glyph_mask) in candidates {
                    let Some(component_index) = i32::from(glyph.0)
                        .checked_add(offset)
                        .and_then(|index| u32::try_from(index).ok())
                    else {
                        continue;
                    };
                    let Some(component_delta) = subtable.components.get(component_index) else {
                        continue;
                    };
                    for (&previous_index, &previous_mask) in &sums {
                        let combined_index = previous_index.wrapping_add(component_delta);
                        *next_sums.entry(combined_index).or_insert(0) |= previous_mask | glyph_mask;
                    }
                }
                sums = next_sums;

                if action & (LIG_ACTION_STORE | LIG_ACTION_LAST) != 0 {
                    for (&ligature_index, &mask) in &sums {
                        if let Some(ligature_glyph) =
                            subtable.ligatures.get(u32::from(ligature_index))
                        {
                            self.propagate(ligature_glyph, mask);
                        }
                    }
                }
                if action & LIG_ACTION_LAST != 0 || sums.is_empty() {
                    break;
                }
            }
        }
    }
}

fn is_printable_ascii_boundary(text: &str, offset: usize) -> bool {
    let bytes = text.as_bytes();
    offset > 0
        && offset < bytes.len()
        && (ASCII_PRINTABLE_START..=ASCII_PRINTABLE_END).contains(&bytes[offset - 1])
        && (ASCII_PRINTABLE_START..=ASCII_PRINTABLE_END).contains(&bytes[offset])
}

/// Whether `offset` (already verified as a printable ASCII boundary) can be merged across a
/// decoration change under `policy` without triggering any cross-boundary glyph substitution.
fn can_merge_runs_at(text: &str, offset: usize, policy: &RunMergePolicy) -> bool {
    let bytes = text.as_bytes();
    let before = bytes[offset - 1];
    let after = bytes[offset];
    match policy {
        RunMergePolicy::None => false,
        RunMergePolicy::ExactAsciiPairs(pairs) => {
            (pairs[(before - ASCII_PRINTABLE_START) as usize] >> (after - ASCII_PRINTABLE_START))
                & 1
                == 0
        }
    }
}

#[derive(Hash, Eq, PartialEq)]
struct FontIdWithSize {
    font_id: FontId,
    font_size: Pixels,
}

/// A handle into the text system, which can be used to compute the wrapped layout of text
pub struct LineWrapperHandle {
    wrapper: Option<LineWrapper>,
    text_system: Arc<TextSystem>,
}

impl Drop for LineWrapperHandle {
    fn drop(&mut self) {
        let mut state = self.text_system.wrapper_pool.lock();
        let wrapper = self.wrapper.take().unwrap();
        state
            .get_mut(&FontIdWithSize {
                font_id: wrapper.font_id,
                font_size: wrapper.font_size,
            })
            .unwrap()
            .push(wrapper.into_char_widths());
    }
}

impl Deref for LineWrapperHandle {
    type Target = LineWrapper;

    fn deref(&self) -> &Self::Target {
        self.wrapper.as_ref().unwrap()
    }
}

impl DerefMut for LineWrapperHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.wrapper.as_mut().unwrap()
    }
}

/// The degree of blackness or stroke thickness of a font. This value ranges from 100.0 to 900.0,
/// with 400.0 as normal.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Serialize, Deserialize, Add, Sub, FromStr)]
#[serde(transparent)]
pub struct FontWeight(pub f32);

impl Display for FontWeight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<f32> for FontWeight {
    fn from(weight: f32) -> Self {
        FontWeight(weight)
    }
}

impl Default for FontWeight {
    #[inline]
    fn default() -> FontWeight {
        FontWeight::NORMAL
    }
}

impl Hash for FontWeight {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u32(u32::from_be_bytes(self.0.to_be_bytes()));
    }
}

impl Eq for FontWeight {}

impl FontWeight {
    /// Thin weight (100), the thinnest value.
    pub const THIN: FontWeight = FontWeight(100.0);
    /// Extra light weight (200).
    pub const EXTRA_LIGHT: FontWeight = FontWeight(200.0);
    /// Light weight (300).
    pub const LIGHT: FontWeight = FontWeight(300.0);
    /// Normal (400).
    pub const NORMAL: FontWeight = FontWeight(400.0);
    /// Medium weight (500, higher than normal).
    pub const MEDIUM: FontWeight = FontWeight(500.0);
    /// Semibold weight (600).
    pub const SEMIBOLD: FontWeight = FontWeight(600.0);
    /// Bold weight (700).
    pub const BOLD: FontWeight = FontWeight(700.0);
    /// Extra-bold weight (800).
    pub const EXTRA_BOLD: FontWeight = FontWeight(800.0);
    /// Black weight (900), the thickest value.
    pub const BLACK: FontWeight = FontWeight(900.0);

    /// All of the font weights, in order from thinnest to thickest.
    pub const ALL: [FontWeight; 9] = [
        Self::THIN,
        Self::EXTRA_LIGHT,
        Self::LIGHT,
        Self::NORMAL,
        Self::MEDIUM,
        Self::SEMIBOLD,
        Self::BOLD,
        Self::EXTRA_BOLD,
        Self::BLACK,
    ];
}

impl schemars::JsonSchema for FontWeight {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "FontWeight".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        use schemars::json_schema;
        json_schema!({
            "type": "number",
            "minimum": Self::THIN,
            "maximum": Self::BLACK,
            "default": Self::default(),
            "description": "Font weight value between 100 (thin) and 900 (black)"
        })
    }
}

/// Allows italic or oblique faces to be selected.
#[derive(Clone, Copy, Eq, PartialEq, Debug, Hash, Default, Serialize, Deserialize, JsonSchema)]
pub enum FontStyle {
    /// A face that is neither italic not obliqued.
    #[default]
    Normal,
    /// A form that is generally cursive in nature.
    Italic,
    /// A typically-sloped version of the regular face.
    Oblique,
}

impl Display for FontStyle {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        Debug::fmt(self, f)
    }
}

/// A styled run of text, for use in [`crate::TextLayout`].
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct TextRun {
    /// A number of utf8 bytes
    pub len: usize,
    /// The font to use for this run.
    pub font: Font,
    /// The color
    pub color: Hsla,
    /// The background color (if any)
    pub background_color: Option<Hsla>,
    /// The underline style (if any)
    pub underline: Option<UnderlineStyle>,
    /// The strikethrough style (if any)
    pub strikethrough: Option<StrikethroughStyle>,
}

#[cfg(all(target_os = "macos", test))]
impl TextRun {
    fn with_len(&self, len: usize) -> Self {
        let mut this = self.clone();
        this.len = len;
        this
    }
}

/// An identifier for a specific glyph, as returned by [`WindowTextSystem::layout_line`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(C)]
pub struct GlyphId(pub u32);

/// Parameters for rendering a glyph, used as cache keys for raster bounds.
///
/// This struct identifies a specific glyph rendering configuration including
/// font, size, subpixel positioning, and scale factor. It's used to look up
/// cached raster bounds and sprite atlas entries.
#[derive(Clone, Debug, PartialEq)]
#[expect(missing_docs)]
pub struct RenderGlyphParams {
    pub font_id: FontId,
    pub glyph_id: GlyphId,
    pub font_size: Pixels,
    pub subpixel_variant: Point<u8>,
    pub scale_factor: f32,
    pub is_emoji: bool,
    pub subpixel_rendering: bool,
    pub dilation: u8,
}

impl Eq for RenderGlyphParams {}

impl Hash for RenderGlyphParams {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.font_id.0.hash(state);
        self.glyph_id.0.hash(state);
        self.font_size.hash(state);
        self.subpixel_variant.hash(state);
        canonical_float_bits(self.scale_factor).hash(state);
        self.is_emoji.hash(state);
        self.subpixel_rendering.hash(state);
        self.dilation.hash(state);
    }
}

/// The configuration details for identifying a specific font.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct Font {
    /// The font family name.
    ///
    /// The special name ".SystemUIFont" is used to identify the system UI font, which varies based on platform.
    pub family: SharedString,

    /// The font features to use.
    pub features: FontFeatures,

    /// The fallbacks fonts to use.
    pub fallbacks: Option<FontFallbacks>,

    /// The font weight.
    pub weight: FontWeight,

    /// The font style.
    pub style: FontStyle,
}

impl Default for Font {
    fn default() -> Self {
        font(".SystemUIFont")
    }
}

/// Get a [`Font`] for a given name.
pub fn font(family: impl Into<SharedString>) -> Font {
    Font {
        family: family.into(),
        features: FontFeatures::default(),
        weight: FontWeight::default(),
        style: FontStyle::default(),
        fallbacks: None,
    }
}

impl Font {
    /// Set this Font to be bold
    pub fn bold(mut self) -> Self {
        self.weight = FontWeight::BOLD;
        self
    }

    /// Set this Font to be italic
    pub fn italic(mut self) -> Self {
        self.style = FontStyle::Italic;
        self
    }
}

/// A struct for storing font metrics.
/// It is used to define the measurements of a typeface.
#[derive(Clone, Copy, Debug)]
pub struct FontMetrics {
    /// The number of font units that make up the "em square",
    /// a scalable grid for determining the size of a typeface.
    pub units_per_em: u32,

    /// The vertical distance from the baseline of the font to the top of the glyph covers.
    pub ascent: f32,

    /// The vertical distance from the baseline of the font to the bottom of the glyph covers.
    pub descent: f32,

    /// The recommended additional space to add between lines of type.
    pub line_gap: f32,

    /// The suggested position of the underline.
    pub underline_position: f32,

    /// The suggested thickness of the underline.
    pub underline_thickness: f32,

    /// The height of a capital letter measured from the baseline of the font.
    pub cap_height: f32,

    /// The height of a lowercase x.
    pub x_height: f32,

    /// The outer limits of the area that the font covers.
    /// Corresponds to the xMin / xMax / yMin / yMax values in the OpenType `head` table
    pub bounding_box: Bounds<f32>,
}

impl FontMetrics {
    /// Returns the vertical distance from the baseline of the font to the top of the glyph covers in pixels.
    pub fn ascent(&self, font_size: Pixels) -> Pixels {
        Pixels((self.ascent / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the vertical distance from the baseline of the font to the bottom of the glyph covers in pixels.
    pub fn descent(&self, font_size: Pixels) -> Pixels {
        Pixels((self.descent / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the recommended additional space to add between lines of type in pixels.
    pub fn line_gap(&self, font_size: Pixels) -> Pixels {
        Pixels((self.line_gap / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the suggested position of the underline in pixels.
    pub fn underline_position(&self, font_size: Pixels) -> Pixels {
        Pixels((self.underline_position / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the suggested thickness of the underline in pixels.
    pub fn underline_thickness(&self, font_size: Pixels) -> Pixels {
        Pixels((self.underline_thickness / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the height of a capital letter measured from the baseline of the font in pixels.
    pub fn cap_height(&self, font_size: Pixels) -> Pixels {
        Pixels((self.cap_height / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the height of a lowercase x in pixels.
    pub fn x_height(&self, font_size: Pixels) -> Pixels {
        Pixels((self.x_height / self.units_per_em as f32) * font_size.0)
    }

    /// Returns the outer limits of the area that the font covers in pixels.
    pub fn bounding_box(&self, font_size: Pixels) -> Bounds<Pixels> {
        (self.bounding_box / self.units_per_em as f32 * font_size.0).map(px)
    }

    /// Returns the recommended baseline offset for the given font size and line height.
    pub fn baseline_offset(&self, font_size: Pixels, line_height: Pixels) -> Pixels {
        let ascent = self.ascent(font_size);
        let descent = self.descent(font_size);
        let padding_top = (line_height - ascent - descent) / 2.;
        padding_top + ascent
    }
}

/// Maps well-known virtual font names to their concrete equivalents.
#[allow(unused)]
pub fn font_name_with_fallbacks<'a>(name: &'a str, system: &'a str) -> &'a str {
    // Note: the "Zed Plex" fonts were deprecated as we are not allowed to use "Plex"
    // in a derived font name. They are essentially indistinguishable from IBM Plex/Lilex,
    // and so retained here for backward compatibility.
    match name {
        ".SystemUIFont" => system,
        ".ZedSans" | "Zed Plex Sans" => "IBM Plex Sans",
        ".ZedMono" | "Zed Plex Mono" => "Lilex",
        _ => name,
    }
}

/// Like [`font_name_with_fallbacks`] but accepts and returns [`SharedString`] references.
#[allow(unused)]
pub fn font_name_with_fallbacks_shared<'a>(
    name: &'a SharedString,
    system: &'a SharedString,
) -> &'a SharedString {
    // Note: the "Zed Plex" fonts were deprecated as we are not allowed to use "Plex"
    // in a derived font name. They are essentially indistinguishable from IBM Plex/Lilex,
    // and so retained here for backward compatibility.
    match name.as_str() {
        ".SystemUIFont" => system,
        ".ZedSans" | "Zed Plex Sans" => const { &SharedString::new_static("IBM Plex Sans") },
        ".ZedMono" | "Zed Plex Mono" => const { &SharedString::new_static("Lilex") },
        _ => name,
    }
}

#[cfg(test)]
pub(crate) mod font_resolution_tests {
    use super::*;
    use crate::{NoopTextSystem, point, size};

    #[test]
    fn caches_resolved_font_fallbacks() {
        let mut text_system = TextSystem::new(Arc::new(NoopTextSystem::new()));
        let requested = font("Missing Font").bold().italic();
        let missing = CachedFont::Missing(Arc::new(anyhow::anyhow!("missing font")));
        {
            let mut font_ids = text_system.font_ids_by_font.write();
            font_ids.insert(requested.clone(), missing.clone());
            for fallback in &text_system.fallback_font_stack {
                font_ids.insert(fallback.clone(), missing.clone());
            }
            font_ids.insert(font("Arial"), CachedFont::Direct(FontId(42)));
        }

        assert_eq!(text_system.resolve_font(&requested), FontId(42));
        assert_eq!(text_system.get_font_for_id(FontId(42)), Some(font("Arial")));

        text_system.fallback_font_stack.clear();
        assert_eq!(text_system.resolve_font(&requested), FontId(42));
    }

    pub(crate) struct CountingTextSystem {
        pub(crate) font_id_calls: AtomicUsize,
        pub(crate) font_metrics_calls: AtomicUsize,
        pub(crate) raster_bounds_calls: AtomicUsize,
        pub(crate) rasterize_calls: AtomicUsize,
        returned_font_id: AtomicUsize,
    }

    impl CountingTextSystem {
        pub(crate) fn new(initial_font_id: usize) -> Self {
            Self {
                font_id_calls: AtomicUsize::new(0),
                font_metrics_calls: AtomicUsize::new(0),
                raster_bounds_calls: AtomicUsize::new(0),
                rasterize_calls: AtomicUsize::new(0),
                returned_font_id: AtomicUsize::new(initial_font_id),
            }
        }
    }

    impl PlatformTextSystem for CountingTextSystem {
        fn add_fonts(&self, _fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
            self.returned_font_id.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn all_font_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn font_id(&self, _descriptor: &Font) -> Result<FontId> {
            self.font_id_calls.fetch_add(1, Ordering::SeqCst);
            Ok(FontId(self.returned_font_id.load(Ordering::SeqCst)))
        }
        fn font_metrics(&self, font_id: FontId) -> FontMetrics {
            self.font_metrics_calls.fetch_add(1, Ordering::SeqCst);
            let mut metrics = NoopTextSystem::new().font_metrics(font_id);
            metrics.units_per_em = 1000 + font_id.0 as u32;
            metrics
        }
        fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
            NoopTextSystem::new().typographic_bounds(font_id, glyph_id)
        }
        fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
            NoopTextSystem::new().advance(font_id, glyph_id)
        }
        fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
            NoopTextSystem::new().glyph_for_char(font_id, ch)
        }
        fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
            self.raster_bounds_calls.fetch_add(1, Ordering::SeqCst);
            if params.glyph_id == GlyphId(0) {
                Ok(Bounds::default())
            } else {
                Ok(Bounds {
                    origin: point(DevicePixels(1), DevicePixels(2)),
                    size: size(DevicePixels(8), DevicePixels(10)),
                })
            }
        }
        fn rasterize_glyph(
            &self,
            _params: &RenderGlyphParams,
            raster_bounds: Bounds<DevicePixels>,
        ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
            self.rasterize_calls.fetch_add(1, Ordering::SeqCst);
            Ok((
                raster_bounds.size,
                vec![0xff; (raster_bounds.size.width.0 * raster_bounds.size.height.0) as usize],
            ))
        }
        fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
            NoopTextSystem::new().layout_line(text, font_size, runs)
        }
        fn recommended_rendering_mode(
            &self,
            font_id: FontId,
            font_size: Pixels,
        ) -> TextRenderingMode {
            NoopTextSystem::new().recommended_rendering_mode(font_id, font_size)
        }
    }

    #[test]
    fn window_text_system_caches_font_resolution_and_metrics() {
        let platform = Arc::new(CountingTextSystem::new(3));
        let text_system = Arc::new(TextSystem::new(platform.clone()));
        let window_text_system = WindowTextSystem::new(text_system.clone());
        let target_font = font("Test Mono");

        assert_eq!(window_text_system.resolve_font(&target_font), FontId(3));
        text_system.font_ids_by_font.write().clear();
        assert_eq!(window_text_system.resolve_font(&target_font), FontId(3));
        assert_eq!(platform.font_id_calls.load(Ordering::SeqCst), 1);

        text_system.add_fonts(Vec::new()).unwrap();
        assert_eq!(window_text_system.resolve_font(&target_font), FontId(4));
        assert_eq!(platform.font_id_calls.load(Ordering::SeqCst), 2);

        let dense_font = FontId(2);
        let overflow_font = FontId(MAX_DENSE_FONT_METRICS + 7);
        assert_eq!(window_text_system.units_per_em(dense_font), 1002);
        assert_eq!(
            window_text_system.bounding_box(dense_font, px(16.)),
            text_system.bounding_box(dense_font, px(16.))
        );
        assert_eq!(
            window_text_system.baseline_offset(dense_font, px(16.), px(24.)),
            text_system.baseline_offset(dense_font, px(16.), px(24.))
        );
        assert_eq!(
            window_text_system.units_per_em(overflow_font),
            1000 + overflow_font.0 as u32
        );
        assert_eq!(platform.font_metrics_calls.load(Ordering::SeqCst), 2);

        text_system.font_metrics.write().clear();
        assert_eq!(window_text_system.units_per_em(dense_font), 1002);
        assert_eq!(platform.font_metrics_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            window_text_system.units_per_em(overflow_font),
            1000 + overflow_font.0 as u32
        );
        assert_eq!(platform.font_metrics_calls.load(Ordering::SeqCst), 3);
    }

    struct StubTextSystem {
        last_layout_runs: Mutex<Vec<FontRun>>,
        table_queries: AtomicUsize,
        font_data: Option<&'static [u8]>,
        override_tables: Mutex<FxHashMap<[u8; 4], Vec<u8>>>,
    }

    impl StubTextSystem {
        fn new() -> Self {
            Self {
                last_layout_runs: Mutex::default(),
                table_queries: AtomicUsize::new(0),
                font_data: None,
                override_tables: Mutex::default(),
            }
        }

        fn set_override_table(&self, tag: [u8; 4], data: Vec<u8>) {
            self.override_tables.lock().insert(tag, data);
        }

        fn clear_override_tables(&self) {
            self.override_tables.lock().clear();
        }
    }

    impl PlatformTextSystem for StubTextSystem {
        fn add_fonts(&self, _fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
            Ok(())
        }
        fn all_font_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn font_id(&self, _descriptor: &Font) -> Result<FontId> {
            Ok(FontId(1))
        }
        fn font_metrics(&self, font_id: FontId) -> FontMetrics {
            NoopTextSystem::new().font_metrics(font_id)
        }
        fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
            NoopTextSystem::new().typographic_bounds(font_id, glyph_id)
        }
        fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
            NoopTextSystem::new().advance(font_id, glyph_id)
        }
        fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
            NoopTextSystem::new().glyph_for_char(font_id, ch)
        }
        fn font_table(&self, _font_id: FontId, tag: &[u8; 4]) -> Option<Vec<u8>> {
            self.table_queries.fetch_add(1, Ordering::Relaxed);
            if let Some(bytes) = self.override_tables.lock().get(tag) {
                return Some(bytes.clone());
            }
            ttf_parser::RawFace::parse(self.font_data?, 0)
                .ok()?
                .table(ttf_parser::Tag::from_bytes(tag))
                .map(|slice| slice.to_vec())
        }
        fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
            NoopTextSystem::new().glyph_raster_bounds(params)
        }
        fn rasterize_glyph(
            &self,
            params: &RenderGlyphParams,
            raster_bounds: Bounds<DevicePixels>,
        ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
            NoopTextSystem::new().rasterize_glyph(params, raster_bounds)
        }
        fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
            *self.last_layout_runs.lock() = runs.to_vec();
            NoopTextSystem::new().layout_line(text, font_size, runs)
        }
        fn recommended_rendering_mode(
            &self,
            font_id: FontId,
            font_size: Pixels,
        ) -> TextRenderingMode {
            NoopTextSystem::new().recommended_rendering_mode(font_id, font_size)
        }
    }

    #[test]
    fn coalesces_runs_and_caches_policy_across_font_sizes_and_windows() {
        let lilex = include_bytes!("../../../assets/fonts/lilex/Lilex-Regular.ttf");
        let text = "a->b c";
        let runs: Vec<TextRun> = text
            .chars()
            .enumerate()
            .map(|(index, ch)| TextRun {
                len: ch.len_utf8(),
                font: font("Lilex"),
                color: crate::hsla(index as f32 / 10., 1., 0.5, 1.),
                ..TextRun::default()
            })
            .collect();

        let mut platform = StubTextSystem::new();
        platform.font_data = Some(lilex);
        let platform = Arc::new(platform);
        let text_system = Arc::new(TextSystem::new(platform.clone()));
        let window_text_system = WindowTextSystem::new(text_system.clone());
        let last_lens = |platform: &StubTextSystem| {
            platform
                .last_layout_runs
                .lock()
                .iter()
                .map(|run| run.len)
                .collect::<Vec<_>>()
        };

        // `a | -` merges, `- | >` stays split (arrow ligature), `> | b | ' ' | c` merges.
        window_text_system.layout_line(text, px(14.), &runs, None);
        assert_eq!(last_lens(&platform), vec![2, 4]);
        let queries_after_first = platform.table_queries.load(Ordering::Relaxed);
        assert!(queries_after_first > 0);

        // Changing font size or using `shape_text` reuses the cached policy without re-reading tables.
        window_text_system
            .shape_text(text.into(), px(22.), &runs, None, None)
            .unwrap();
        assert_eq!(last_lens(&platform), vec![2, 4]);
        assert_eq!(
            platform.table_queries.load(Ordering::Relaxed),
            queries_after_first
        );

        // A second window sharing the TextSystem also reuses the shared policy cache.
        let second_window = WindowTextSystem::new(text_system.clone());
        second_window.layout_line(text, px(18.), &runs, None);
        assert_eq!(last_lens(&platform), vec![2, 4]);
        assert_eq!(
            platform.table_queries.load(Ordering::Relaxed),
            queries_after_first
        );

        // Adding fonts invalidates both the shared and per-window policy caches.
        text_system.add_fonts(Vec::new()).unwrap();
        window_text_system.layout_line(text, px(14.), &runs, None);
        assert!(platform.table_queries.load(Ordering::Relaxed) > queries_after_first);
    }

    #[test]
    fn background_color_only_changes_do_not_split_font_runs() {
        let platform = Arc::new(StubTextSystem::new());
        let text_system = Arc::new(TextSystem::new(platform.clone()));
        let window_text_system = WindowTextSystem::new(text_system);

        let text = "hello";
        let runs = [
            TextRun {
                len: 2,
                font: font("NoTables"),
                color: crate::black(),
                background_color: None,
                ..TextRun::default()
            },
            TextRun {
                len: 3,
                font: font("NoTables"),
                color: crate::black(),
                background_color: Some(crate::red()),
                ..TextRun::default()
            },
        ];

        // Even with RunMergePolicy::None (no font tables), background-only changes must not split
        // FontRuns in either `layout_line` or `shape_text`.
        window_text_system.layout_line(text, px(14.), &runs, None);
        assert_eq!(
            platform
                .last_layout_runs
                .lock()
                .iter()
                .map(|run| run.len)
                .collect::<Vec<_>>(),
            vec![5]
        );

        let wrapped = window_text_system
            .shape_text(text.into(), px(14.), &runs, None, None)
            .unwrap();
        assert_eq!(
            platform
                .last_layout_runs
                .lock()
                .iter()
                .map(|run| run.len)
                .collect::<Vec<_>>(),
            vec![5]
        );
        assert_eq!(wrapped[0].decoration_runs.len(), 2);
    }

    #[test]
    fn opentype_table_analysis_splits_substitutions_and_merges_kerning_and_inert_pairs() {
        let lilex_face = ttf_parser::Face::parse(
            include_bytes!("../../../assets/fonts/lilex/Lilex-Regular.ttf"),
            0,
        )
        .unwrap();
        let lilex_policy = RunMergePolicy::ExactAsciiPairs(Arc::new(
            analyze_face_ascii_pairs(&lilex_face, None).unwrap(),
        ));
        let can_merge = |policy: &RunMergePolicy, text: &str, offset: usize| {
            is_printable_ascii_boundary(text, offset) && can_merge_runs_at(text, offset, policy)
        };

        assert!(can_merge(&lilex_policy, "Vec::with_capacity", 3)); // c | :
        assert!(!can_merge(&lilex_policy, "Vec::with_capacity", 4)); // : | :
        assert!(can_merge(&lilex_policy, "Vec::with_capacity", 5)); // : | w
        assert!(can_merge(&lilex_policy, "foo(bar);", 3)); // o | (
        assert!(can_merge(&lilex_policy, "foo(bar);", 4)); // ( | b
        assert!(can_merge(&lilex_policy, "foo(bar);", 8)); // ) | ;
        assert!(!can_merge(&lilex_policy, "0xFF", 1)); // 0 | x
        assert!(!can_merge(&lilex_policy, "0xFF", 2)); // x | F
        assert!(can_merge(&lilex_policy, "0xFF", 3)); // F | F
        assert!(!can_merge(&lilex_policy, "10:20", 2)); // 0 | :
        assert!(!can_merge(&lilex_policy, "10:20", 3)); // : | 2
        assert!(!can_merge(&lilex_policy, "a->b", 2)); // - | >
        assert!(!can_merge(&lilex_policy, "a===b", 2)); // = | =
        assert!(can_merge(&lilex_policy, "a b", 1)); // a | space
        assert!(can_merge(&lilex_policy, "a b", 2)); // space | b

        let plex_face = ttf_parser::Face::parse(
            include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"),
            0,
        )
        .unwrap();
        let plex_policy = RunMergePolicy::ExactAsciiPairs(Arc::new(
            analyze_face_ascii_pairs(&plex_face, None).unwrap(),
        ));
        assert!(can_merge(&plex_policy, "a b", 1));
        assert!(can_merge(&plex_policy, "a b", 2));
        assert!(can_merge(&plex_policy, "AV", 1)); // GPOS kerning pair merges across colors
        assert!(!can_merge(&plex_policy, "fi", 1)); // GSUB ligature stays split
        assert!(can_merge(&plex_policy, "foo(bar)", 4));
    }

    #[test]
    fn opentype_format2_contextual_rules_with_null_class_zero_are_not_skipped() {
        let plex_bytes =
            include_bytes!("../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");
        let plex_face = ttf_parser::Face::parse(plex_bytes, 0).unwrap();
        let glyph_a = plex_face.glyph_index('a').unwrap().0;
        let glyph_b = plex_face.glyph_index('b').unwrap().0;
        let glyph_w = plex_face.glyph_index('w').unwrap().0;
        let glyph_x = plex_face.glyph_index('x').unwrap().0;
        let glyph_y = plex_face.glyph_index('y').unwrap().0;

        let push_u16 = |buf: &mut Vec<u8>, value: u16| buf.extend_from_slice(&value.to_be_bytes());

        // Build a ContextLookup::Format2 subtable: coverage = [glyph_a], classes = {a: 1, b: 2},
        // sets = [NULL (class 0), rule_set_for_class_1 ([input class 2])].
        let mut context_subtable = Vec::new();
        let cov_offset = 12u16;
        let class_offset = 18u16;
        let set_offset = 30u16;
        push_u16(&mut context_subtable, 2); // format 2
        push_u16(&mut context_subtable, cov_offset);
        push_u16(&mut context_subtable, class_offset);
        push_u16(&mut context_subtable, 2); // class_set_count = 2 (class 0 = NULL, class 1 = set)
        push_u16(&mut context_subtable, 0); // sets[0] = NULL
        push_u16(&mut context_subtable, set_offset); // sets[1]
        debug_assert_eq!(context_subtable.len(), cov_offset as usize);
        // Coverage Format 1: [glyph_a]
        push_u16(&mut context_subtable, 1);
        push_u16(&mut context_subtable, 1);
        push_u16(&mut context_subtable, glyph_a);
        debug_assert_eq!(context_subtable.len(), class_offset as usize);
        // ClassDef Format 2 (sorted ranges)
        let mut class_ranges = [(glyph_a, 1u16), (glyph_b, 2u16)];
        class_ranges.sort_by_key(|&(glyph, _)| glyph);
        push_u16(&mut context_subtable, 2);
        push_u16(&mut context_subtable, 2);
        for (glyph, class_id) in class_ranges {
            push_u16(&mut context_subtable, glyph);
            push_u16(&mut context_subtable, glyph);
            push_u16(&mut context_subtable, class_id);
        }
        // ClassDef Format 2 is 4 + 2*6 = 16 bytes -> set_offset is 18 + 16 = 34.
        let actual_set_offset = context_subtable.len() as u16;
        context_subtable[10..12].copy_from_slice(&actual_set_offset.to_be_bytes());
        // ClassSequenceRuleSet: 1 rule at relative offset 4
        push_u16(&mut context_subtable, 1);
        push_u16(&mut context_subtable, 4);
        // ClassSequenceRule: glyph_count = 2 (1 extra input class = 2), lookup_count = 0
        push_u16(&mut context_subtable, 2);
        push_u16(&mut context_subtable, 0);
        push_u16(&mut context_subtable, 2);

        // Build a ChainedContextLookup::Format2 subtable: backtrack [w:1], input [x:1],
        // lookahead [y:1], with sets[0] = NULL and sets[1] = rule.
        let mut chained_subtable = Vec::new();
        push_u16(&mut chained_subtable, 2); // format 2
        let chained_cov_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // coverage offset
        let chained_bt_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // backtrack class def offset
        let chained_in_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // input class def offset
        let chained_la_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // lookahead class def offset
        push_u16(&mut chained_subtable, 2); // class_set_count = 2
        push_u16(&mut chained_subtable, 0); // sets[0] = NULL
        let chained_set_pos = chained_subtable.len();
        push_u16(&mut chained_subtable, 0); // sets[1]

        let patch_u16 = |buf: &mut [u8], pos: usize, value: u16| {
            buf[pos..pos + 2].copy_from_slice(&value.to_be_bytes());
        };
        let off = chained_subtable.len() as u16;
        patch_u16(&mut chained_subtable, chained_cov_pos, off);
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, glyph_x);

        let write_single_class = |buf: &mut Vec<u8>, glyph: u16| -> u16 {
            let offset = buf.len() as u16;
            push_u16(buf, 2); // Format 2
            push_u16(buf, 1); // 1 range
            push_u16(buf, glyph);
            push_u16(buf, glyph);
            push_u16(buf, 1);
            offset
        };
        let off = write_single_class(&mut chained_subtable, glyph_w);
        patch_u16(&mut chained_subtable, chained_bt_pos, off);
        let off = write_single_class(&mut chained_subtable, glyph_x);
        patch_u16(&mut chained_subtable, chained_in_pos, off);
        let off = write_single_class(&mut chained_subtable, glyph_y);
        patch_u16(&mut chained_subtable, chained_la_pos, off);

        let off = chained_subtable.len() as u16;
        patch_u16(&mut chained_subtable, chained_set_pos, off);
        push_u16(&mut chained_subtable, 1); // 1 rule
        push_u16(&mut chained_subtable, 4); // relative offset
        // ChainedClassSequenceRule: backtrack=[1], input=[], lookahead=[1], lookups=[]
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 1); // input glyph count = 1 (0 trailing)
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 1);
        push_u16(&mut chained_subtable, 0);

        // Wrap both lookups in a minimal GSUB v1.0 table.
        let mut gsub = Vec::new();
        push_u16(&mut gsub, 1); // major
        push_u16(&mut gsub, 0); // minor
        push_u16(&mut gsub, 10); // ScriptList offset (empty)
        push_u16(&mut gsub, 12); // FeatureList offset (empty)
        push_u16(&mut gsub, 14); // LookupList offset
        push_u16(&mut gsub, 0); // ScriptList count
        push_u16(&mut gsub, 0); // FeatureList count
        let lookup_list_start = gsub.len();
        push_u16(&mut gsub, 2); // 2 lookups
        let lookup0_off_pos = gsub.len();
        push_u16(&mut gsub, 0);
        let lookup1_off_pos = gsub.len();
        push_u16(&mut gsub, 0);

        let lookup0_start = gsub.len();
        patch_u16(
            &mut gsub,
            lookup0_off_pos,
            (lookup0_start - lookup_list_start) as u16,
        );
        push_u16(&mut gsub, 5); // LookupType 5 (Context)
        push_u16(&mut gsub, 0); // LookupFlag
        push_u16(&mut gsub, 1); // subtable count
        push_u16(&mut gsub, 8); // subtable offset relative to lookup
        gsub.extend_from_slice(&context_subtable);

        let lookup1_start = gsub.len();
        patch_u16(
            &mut gsub,
            lookup1_off_pos,
            (lookup1_start - lookup_list_start) as u16,
        );
        push_u16(&mut gsub, 6); // LookupType 6 (ChainedContext)
        push_u16(&mut gsub, 0); // LookupFlag
        push_u16(&mut gsub, 1); // subtable count
        push_u16(&mut gsub, 8); // subtable offset relative to lookup
        gsub.extend_from_slice(&chained_subtable);

        let mut platform = StubTextSystem::new();
        platform.font_data = Some(plex_bytes);
        platform.set_override_table(*b"GSUB", gsub);

        let policy = compute_run_merge_policy(&platform, FontId(1));
        assert!(matches!(policy, RunMergePolicy::ExactAsciiPairs(_)));
        assert!(!can_merge_runs_at("ab", 1, &policy));
        assert!(!can_merge_runs_at("wxy", 1, &policy));
        assert!(!can_merge_runs_at("wxy", 2, &policy));
        assert!(can_merge_runs_at("ac", 1, &policy));
    }

    #[test]
    fn policy_falls_back_to_none_for_legacy_mort_silf_and_unsupported_morx_versions() {
        let lilex = include_bytes!("../../../assets/fonts/lilex/Lilex-Regular.ttf");
        let mut platform = StubTextSystem::new();
        platform.font_data = Some(lilex);
        assert!(matches!(
            compute_run_merge_policy(&platform, FontId(1)),
            RunMergePolicy::ExactAsciiPairs(_)
        ));

        for (tag, payload) in [
            (*b"mort", vec![0; 8]),
            (*b"Silf", vec![0; 8]),
            (*b"morx", vec![0, 3, 0, 0, 0, 0, 0, 0]), // morx v3 unsupported by ttf-parser
        ] {
            platform.clear_override_tables();
            platform.set_override_table(tag, payload);
            assert_eq!(
                compute_run_merge_policy(&platform, FontId(1)),
                RunMergePolicy::None,
                "expected fallback to None for {:?}",
                std::str::from_utf8(&tag)
            );
        }
    }
}

#[cfg(test)]
mod line_wrapper_pool_tests {
    use super::*;
    use crate::NoopTextSystem;

    #[test]
    fn pooled_line_wrappers_do_not_retain_text_system() {
        let text_system = Arc::new(TextSystem::new(Arc::new(NoopTextSystem::new())));
        let weak_text_system = Arc::downgrade(&text_system);

        let mut wrapper = text_system.line_wrapper(font(".ZedMono"), px(16.));
        let fragments = [LineFragment::text("hello world")];
        wrapper
            .wrap_line(&fragments, px(40.), IndentAdjustment::default())
            .for_each(drop);
        drop(wrapper);
        drop(text_system);

        assert!(weak_text_system.upgrade().is_none());
    }
}

#[cfg(test)]
mod missing_glyph_tests {
    use super::*;
    use futures::FutureExt as _;

    #[test]
    fn bounds_retained_missing_glyphs() {
        let (reporter, mut receiver) = missing_glyph_channel();
        reporter.report(
            (0..MAX_REPORTED_MISSING_GLYPHS)
                .map(|index| {
                    MissingGlyph::new(index.to_string().into(), FallbackFontClass::Proportional)
                })
                .collect(),
        );
        assert!(receiver.recv().now_or_never().unwrap().is_ok());

        let newest = MissingGlyph::new("newest".into(), FallbackFontClass::Monospace);
        reporter.report(vec![newest.clone()]);
        assert!(receiver.recv().now_or_never().unwrap().is_ok());

        let state = &receiver.state;
        assert_eq!(state.reported.len(), MAX_REPORTED_MISSING_GLYPHS);
        assert_eq!(state.reported_order.len(), MAX_REPORTED_MISSING_GLYPHS);
        assert!(state.reported.contains(&newest));
    }

    #[test]
    fn dropping_receiver_closes_and_clears_reports() {
        let (reporter, receiver) = missing_glyph_channel();
        reporter.report(vec![missing_glyph("missing")]);

        drop(receiver);

        assert!(reporter.sender.is_closed());
        assert!(reporter.sender.is_empty());
    }

    fn missing_glyph_channel() -> (MissingGlyphReporter, MissingGlyphReceiver) {
        let (sender, receiver) = async_channel::bounded(MAX_REPORTED_MISSING_GLYPHS);
        let generation = Arc::<AtomicUsize>::default();
        let reporter = MissingGlyphReporter {
            generation: generation.clone(),
            sender,
        };
        let receiver = MissingGlyphReceiver {
            state: MissingGlyphState::default(),
            generation,
            receiver,
        };
        (reporter, receiver)
    }

    fn missing_glyph(grapheme: &'static str) -> MissingGlyph {
        MissingGlyph::new(grapheme.into(), FallbackFontClass::Proportional)
    }
}
