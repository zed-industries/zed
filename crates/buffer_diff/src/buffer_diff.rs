mod diff_projection;
mod hunk;
mod index_edits;
mod row_alignment;
mod whitespace;
#[cfg(test)]
mod whitespace_tests;

pub use hunk::{
    DiffHunk, DiffHunkSecondaryStatus, DiffHunkStatus, DiffHunkStatusKind, DiffHunkSummary,
    DiffSettings, MAX_WORD_DIFF_LINE_COUNT, PendingHunk, PendingSense,
};
pub use whitespace::WhitespaceDiffFilter;

use gpui::{
    AnyWeakEntity, App, AppContext as _, Context, Entity, EntityId, EventEmitter, Subscription,
    Task,
};
use hunk::{HunkSink, InternalDiffHunk, ResolvedDiffOptions, ViewParts, ranges_overlap};
use imara_diff::{Algorithm, Diff, InternedInput, sources::lines};
pub use language::language_settings::WhitespaceDiffMode;
use language::{
    Capability, DiffOptions, Language, LanguageId, LanguageName, LanguageRegistry,
    language_settings::LanguageSettings,
};
use rope::Rope;
use std::{
    cmp::Ordering,
    collections::HashMap,
    iter,
    ops::{Range, RangeInclusive},
    sync::Arc,
};
use sum_tree::SumTree;
use text::{Anchor, Bias, BufferId, OffsetRangeExt, Patch, Point, ToOffset as _};
use util::{ResultExt, debug_panic};
use whitespace::{WhitespaceModeDiff, compute_whitespace_and_alignment_hunks};

pub struct BufferDiff {
    pub buffer_id: BufferId,
    base_text_buffer: Entity<language::Buffer>,
    file: Option<Arc<dyn language::File>>,
    diff_snapshot: Option<BufferDiffSnapshot>,
    secondary_diff: Option<Entity<BufferDiff>>,
    buffer_snapshot: text::BufferSnapshot,
    operations: Option<Arc<dyn DiffOperations>>,
    viewers: Viewers,
    settings_language: Option<Arc<Language>>,
    diff_changed_events: usize,
    secondary_events: SecondaryEvents,
}

struct Viewers {
    filters: HashMap<EntityId, (AnyWeakEntity, WhitespaceDiffFilter)>,
    recalculate_modes_task: Task<()>,
    reconciles_modes: bool,
}

impl Default for Viewers {
    fn default() -> Self {
        Self {
            filters: HashMap::default(),
            recalculate_modes_task: Task::ready(()),
            reconciles_modes: false,
        }
    }
}

#[derive(Default)]
struct SecondaryEvents {
    heard: usize,
    reported: Option<usize>,
    _subscription: Option<Subscription>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunkSelection {
    pub buffer_range: Range<Anchor>,
    pub diff_base_byte_range: Range<usize>,
    pub whitespace_diff_filter: WhitespaceDiffFilter,
}

impl DiffSettings {
    pub fn new(settings: &LanguageSettings, filter: WhitespaceDiffFilter) -> Self {
        Self {
            whitespace_diff_mode: filter.effective_mode(settings.whitespace_diff_mode),
            word_diff_enabled: settings.word_diff_enabled,
        }
    }

    pub fn for_buffer(buffer: &language::Buffer, filter: WhitespaceDiffFilter, cx: &App) -> Self {
        let language_name = buffer.language().map(|language| language.name());
        Self::new(
            &LanguageSettings::resolve(Some(buffer), language_name.as_ref(), cx),
            filter,
        )
    }
}

/// Refuses a stage, unstage or restore while a diff it reads has not yet
/// computed the whitespace mode the view shows: its raw hunks include changes
/// the view hides, so acting on them would touch hidden whitespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WhitespaceModePending;

impl std::fmt::Display for WhitespaceModePending {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "The diff is still applying its whitespace setting. Nothing was changed; try again.",
        )
    }
}

impl std::error::Error for WhitespaceModePending {}

pub trait DiffOperations {
    fn supports_staging(&self) -> bool;
    fn supports_unstaging(&self) -> bool;
    fn supports_restore(&self) -> bool;
    /// Resolves once the change is written. An error means the hunks were not staged.
    fn stage(
        &self,
        _diff: Entity<BufferDiff>,
        _buffer: Option<Entity<language::Buffer>>,
        _hunks: Vec<DiffHunkSelection>,
        _cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        Task::ready(Ok(()))
    }
    /// Resolves once the change is written. An error means the hunks were not unstaged.
    fn unstage(
        &self,
        _diff: Entity<BufferDiff>,
        _buffer: Option<Entity<language::Buffer>>,
        _hunks: Vec<DiffHunkSelection>,
        _cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        Task::ready(Ok(()))
    }
}

pub struct RestoreDiffOperations;

impl DiffOperations for RestoreDiffOperations {
    fn supports_staging(&self) -> bool {
        false
    }

    fn supports_unstaging(&self) -> bool {
        false
    }

    fn supports_restore(&self) -> bool {
        true
    }
}

#[cfg(any(test, feature = "test-support"))]
struct TestDiffOperations;

#[cfg(any(test, feature = "test-support"))]
impl DiffOperations for TestDiffOperations {
    fn supports_staging(&self) -> bool {
        true
    }

    fn supports_unstaging(&self) -> bool {
        true
    }

    fn supports_restore(&self) -> bool {
        true
    }
}

#[derive(Clone)]
pub struct BufferDiffSnapshot {
    hunks: SumTree<InternalDiffHunk>,
    computation: DiffComputation,
    pending_hunks: SumTree<PendingHunk>,
    base_text: language::BufferSnapshot,
    base_text_exists: bool,
    buffer_snapshot: text::BufferSnapshot,
    secondary_diff: Option<Arc<BufferDiffSnapshot>>,
}

impl std::fmt::Debug for BufferDiffSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferDiffSnapshot")
            .field("hunks", &self.hunks)
            .field("settings", &self.computation.settings)
            .field("mode_diffs_len", &self.computation.mode_diffs.len())
            .field("remote_id", &self.base_text.remote_id())
            .field("secondary_diff", &self.secondary_diff)
            .finish()
    }
}

#[derive(Clone)]
pub struct BufferDiffUpdate {
    hunks: SumTree<InternalDiffHunk>,
    computation: DiffComputation,
    base_text: language::BufferSnapshot,
    base_text_exists: bool,
    buffer_snapshot: text::BufferSnapshot,
}

impl BufferDiffUpdate {
    pub fn set_base_text_snapshot(
        &mut self,
        base_text: language::BufferSnapshot,
        base_text_exists: bool,
    ) {
        self.base_text = base_text;
        self.base_text_exists = base_text_exists;
    }
}

#[derive(Clone)]
struct DiffComputation {
    settings: DiffSettings,
    /// The base text's language, or the settings language when the base text has none. Kept by
    /// id rather than name, because a language that is reloaded, as by an extension, keeps its
    /// name but gets a new id, and may tokenize words differently.
    language_id: Option<LanguageId>,
    /// Only the whitespace modes a viewer requests.
    mode_diffs: Vec<WhitespaceModeDiff>,
}

impl DiffComputation {
    fn exact(language_id: Option<LanguageId>) -> Self {
        Self {
            settings: DiffSettings {
                whitespace_diff_mode: WhitespaceDiffMode::None,
                word_diff_enabled: true,
            },
            language_id,
            mode_diffs: Vec::new(),
        }
    }
}

impl BufferDiffSnapshot {
    #[cfg(test)]
    fn new_sync(
        buffer: &text::BufferSnapshot,
        diff_base: String,
        cx: &mut gpui::TestAppContext,
    ) -> BufferDiffSnapshot {
        let buffer_diff = cx.new(|cx| BufferDiff::new_with_base_text(&diff_base, buffer, cx));
        buffer_diff.update(cx, |buffer_diff, cx| buffer_diff.snapshot(cx))
    }

    pub fn buffer_id(&self) -> BufferId {
        self.buffer_snapshot.remote_id()
    }

    pub fn buffer_snapshot(&self) -> &text::BufferSnapshot {
        &self.buffer_snapshot
    }

    pub fn whitespace_diff_mode(&self) -> WhitespaceDiffMode {
        self.computation.settings.whitespace_diff_mode
    }

    pub fn word_diff_enabled(&self) -> bool {
        self.computation.settings.word_diff_enabled
    }

    /// Until the snapshot holds the mode `filter` asks for, the view shows the exact diff.
    pub fn view(&self, filter: WhitespaceDiffFilter) -> DiffView<'_> {
        let requested_mode = filter.effective_mode(self.whitespace_diff_mode());
        let mode = if self.has_whitespace_diff_mode(requested_mode) {
            requested_mode
        } else {
            WhitespaceDiffMode::None
        };
        DiffView {
            snapshot: self,
            filter,
            mode,
        }
    }

    pub fn has_whitespace_diff_mode(&self, mode: WhitespaceDiffMode) -> bool {
        mode == WhitespaceDiffMode::None || !self.base_text_exists || self.mode_diff(mode).is_some()
    }

    fn mode_diff(&self, mode: WhitespaceDiffMode) -> Option<&WhitespaceModeDiff> {
        self.computation
            .mode_diffs
            .iter()
            .find(|entry| entry.mode == mode)
    }

    fn stored_modes(&self) -> impl Iterator<Item = WhitespaceDiffMode> + '_ {
        self.computation.mode_diffs.iter().map(|entry| entry.mode)
    }

    /// The exact diff's mode followed by every stored mode.
    fn active_whitespace_modes(&self) -> Vec<WhitespaceDiffMode> {
        iter::once(WhitespaceDiffMode::None)
            .chain(self.stored_modes())
            .collect()
    }

    pub(crate) fn active_hunks_for_mode(
        &self,
        mode: WhitespaceDiffMode,
    ) -> &SumTree<InternalDiffHunk> {
        self.mode_diff(mode)
            .map_or(&self.hunks, |entry| &entry.whitespace_hunks)
    }

    pub(crate) fn active_alignment_hunks_for_mode(
        &self,
        mode: WhitespaceDiffMode,
    ) -> &SumTree<InternalDiffHunk> {
        self.mode_diff(mode)
            .map_or(&self.hunks, |entry| &entry.alignment_hunks)
    }

    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty()
    }

    pub fn changed_row_counts(&self) -> (u32, u32) {
        let summary = self.hunks.summary();
        (summary.added_rows, summary.removed_rows)
    }

    pub fn base_text_string(&self) -> Option<String> {
        self.base_text_exists.then(|| self.base_text.text())
    }

    pub fn base_text_exists(&self) -> bool {
        self.base_text_exists
    }

    pub fn secondary_diff(&self) -> Option<&BufferDiffSnapshot> {
        self.secondary_diff.as_deref()
    }

    pub fn buffer_version(&self) -> &clock::Global {
        self.buffer_snapshot.version()
    }

    #[ztracing::instrument(skip_all)]
    pub fn hunks_intersecting_range<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.view(WhitespaceDiffFilter::Disabled)
            .hunks_intersecting_range(range, buffer)
    }

    /// Like [`hunks_intersecting_range`], but ignores optimistic pending hunks
    /// (both secondary-status overrides and suppressions) and does not compute a
    /// secondary status.
    pub fn raw_hunks_intersecting_range<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.view(WhitespaceDiffFilter::Disabled)
            .raw_hunks_intersecting_range(range, buffer)
    }

    /// Maps a range in this diff's main buffer to the range it covers in the
    /// base text, expanding to whole hunks wherever the range endpoints fall
    /// inside or touch a hunk (`edit_for_old_position` is inclusive on both
    /// boundaries, matching `raw_hunks_intersecting_range`). Used by the
    /// index-write path to compute the index-coordinate footprint of a staging
    /// operation; like the raw hunks, the mapping ignores optimistic pending
    /// hunks.
    pub fn base_text_range_for_buffer_range(
        &self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
    ) -> Range<usize> {
        self.view(WhitespaceDiffFilter::Disabled)
            .base_text_range_for_buffer_range(range, buffer)
    }

    pub fn hunks_intersecting_range_rev<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.view(WhitespaceDiffFilter::Disabled)
            .hunks_intersecting_range_rev(range, buffer)
    }

    pub fn hunks_intersecting_base_text_range<'a>(
        &'a self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.view(WhitespaceDiffFilter::Disabled)
            .hunks_intersecting_base_text_range(range, main_buffer)
    }

    pub fn hunks_intersecting_base_text_range_rev<'a>(
        &'a self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.view(WhitespaceDiffFilter::Disabled)
            .hunks_intersecting_base_text_range_rev(range, main_buffer)
    }

    pub fn hunks<'a>(
        &'a self,
        buffer_snapshot: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.view(WhitespaceDiffFilter::Disabled)
            .hunks(buffer_snapshot)
    }

    pub fn hunks_in_row_range<'a>(
        &'a self,
        range: Range<u32>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.view(WhitespaceDiffFilter::Disabled)
            .hunks_in_row_range(range, buffer)
    }

    pub fn range_to_hunk_range(
        &self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
    ) -> (Option<Range<Anchor>>, Option<Range<usize>>) {
        self.view(WhitespaceDiffFilter::Disabled)
            .range_to_hunk_range(range, buffer)
    }

    /// The range of this diff's hunks, in every whitespace mode it holds, whose secondary status a
    /// change of the secondary diff over `secondary_changed_range` can affect.
    fn hunk_ranges_for_secondary_change(
        &self,
        secondary_changed_range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
    ) -> (Option<Range<Anchor>>, Option<Range<usize>>) {
        // The secondary diff may already have observed edits that this diff
        // has not, in which case its anchors cannot be resolved here.
        let secondary_changed_range = if buffer.can_resolve(&secondary_changed_range.start)
            && buffer.can_resolve(&secondary_changed_range.end)
        {
            secondary_changed_range
        } else {
            text::Anchor::min_max_range_for_buffer(buffer.remote_id())
        };
        let mut hunk_range = None;
        let mut base_range = None;
        for mode in &self.active_whitespace_modes() {
            let (mode_hunk_range, mode_base_range) = self
                .view(WhitespaceDiffFilter::Override(*mode))
                .range_to_hunk_range(secondary_changed_range.clone(), buffer);
            union_optional_anchor_ranges(&mut hunk_range, mode_hunk_range, buffer);
            union_optional_byte_ranges(&mut base_range, mode_base_range);
        }
        (hunk_range, base_range)
    }

    #[cfg(test)]
    pub(crate) fn patch_for_buffer_range_naive(
        &self,
        buffer: &text::BufferSnapshot,
    ) -> Patch<Point> {
        diff_projection::patch_for_buffer_range_naive(
            self.view(WhitespaceDiffFilter::FollowSettings).parts(),
            buffer,
        )
    }

    #[cfg(test)]
    pub(crate) fn patch_for_base_text_range_naive(
        &self,
        buffer: &text::BufferSnapshot,
    ) -> Patch<Point> {
        diff_projection::patch_for_base_text_range_naive(
            self.view(WhitespaceDiffFilter::FollowSettings).parts(),
            buffer,
        )
    }

    pub fn base_text(&self) -> &language::BufferSnapshot {
        &self.base_text
    }

    /// If this function returns `true`, the base texts are equal. If this
    /// function returns `false`, they might be equal, but might not. This
    /// result is used to avoid recalculating diffs in situations where we know
    /// nothing has changed.
    pub fn base_texts_definitely_eq(&self, other: &Self) -> bool {
        if self.base_text_exists != other.base_text_exists {
            return false;
        }
        let left = &self.base_text;
        let right = &other.base_text;
        let (old_id, old_version, old_empty) = (left.remote_id(), left.version(), left.is_empty());
        let (new_id, new_version, new_empty) =
            (right.remote_id(), right.version(), right.is_empty());
        (new_id == old_id && new_version == old_version) || (new_empty && old_empty)
    }
}

/// A diff snapshot the way a view with one whitespace filter shows it. A view resolves the filter
/// to one mode for every query, so a hunk list, its staged status and the rows the split view
/// aligns never mix two modes. With `WhitespaceDiffFilter::Disabled`, which regular editors use,
/// each method returns what the snapshot method of the same name returns.
#[derive(Clone, Copy)]
pub struct DiffView<'a> {
    snapshot: &'a BufferDiffSnapshot,
    filter: WhitespaceDiffFilter,
    mode: WhitespaceDiffMode,
}

impl<'a> DiffView<'a> {
    pub fn snapshot(self) -> &'a BufferDiffSnapshot {
        self.snapshot
    }

    /// The mode this view shows: the one its filter asks for once the snapshot
    /// holds it, and `None` until then.
    pub fn mode(self) -> WhitespaceDiffMode {
        self.mode
    }

    pub fn settings(self) -> DiffSettings {
        DiffSettings {
            whitespace_diff_mode: self.mode,
            word_diff_enabled: self.snapshot.word_diff_enabled(),
        }
    }

    /// Whether the snapshot already holds the hunks the filter asks for.
    /// Staging from a view that does not would act on hunks it hides.
    pub fn has_requested_mode(self) -> bool {
        self.snapshot.has_whitespace_diff_mode(
            self.filter
                .effective_mode(self.snapshot.whitespace_diff_mode()),
        )
    }

    /// Whether this view, and its secondary's view when the diff has one, hold the hunks the filter
    /// asks for in the same mode, so an action on this view's hunks that also changes the
    /// secondary's base text follows what the view shows.
    pub fn is_ready(self) -> bool {
        self.has_requested_mode()
            && self
                .snapshot
                .secondary_diff
                .as_deref()
                .is_none_or(|secondary| self.pairs_with(secondary.view(self.filter)))
    }

    fn pairs_with(self, other: DiffView<'_>) -> bool {
        self.has_requested_mode() && other.has_requested_mode() && self.mode == other.mode
    }

    fn visible_hunks(self) -> &'a SumTree<InternalDiffHunk> {
        self.snapshot.active_hunks_for_mode(self.mode)
    }

    pub(crate) fn alignment_hunks(self) -> &'a SumTree<InternalDiffHunk> {
        self.snapshot.active_alignment_hunks_for_mode(self.mode)
    }

    pub fn is_empty(self) -> bool {
        self.visible_hunks().is_empty()
    }

    pub fn changed_row_counts(self) -> (u32, u32) {
        let summary = self.visible_hunks().summary();
        (summary.added_rows, summary.removed_rows)
    }

    pub fn hunks_intersecting_range(
        self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let range = range.to_offset(buffer);
        let filter = move |summary: &DiffHunkSummary| {
            let summary_range = summary.buffer_range.to_offset(buffer);
            let before_start = summary_range.end < range.start;
            let after_end = summary_range.start > range.end;
            !before_start && !after_end
        };
        self.hunks_intersecting_range_impl(filter, buffer)
    }

    /// See [`BufferDiffSnapshot::raw_hunks_intersecting_range`].
    pub fn raw_hunks_intersecting_range(
        self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let range = range.to_offset(buffer);
        let filter = move |summary: &DiffHunkSummary| {
            let summary_range = summary.buffer_range.to_offset(buffer);
            !(summary_range.end < range.start) && !(summary_range.start > range.end)
        };
        self.visible_hunks()
            .filter::<_, DiffHunkSummary>(buffer, filter)
            .map(move |hunk| {
                let buffer_range = hunk.buffer_range.clone();
                DiffHunk {
                    range: buffer_range.to_point(buffer),
                    diff_base_byte_range: hunk.diff_base_byte_range.clone(),
                    buffer_range,
                    secondary_status: DiffHunkSecondaryStatus::NoSecondaryHunk,
                    base_word_diffs: hunk.base_word_diffs.clone(),
                    buffer_word_diffs: hunk.buffer_word_diffs.clone(),
                }
            })
    }

    pub fn hunks_intersecting_range_rev(
        self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.buffer_range.end.cmp(&range.start, buffer).is_lt();
            let after_end = summary.buffer_range.start.cmp(&range.end, buffer).is_gt();
            !before_start && !after_end
        };
        self.hunks_intersecting_range_rev_impl(filter, buffer)
    }

    /// The hunks of this view a Git action on `selection` acts on.
    ///
    /// Without a whitespace mode a selection picks every hunk its range meets. Under a whitespace
    /// mode, a selection made from a hunk this view still shows picks that hunk alone: its neighbor
    /// can touch it, and a range query returns touching hunks too. Any other selection picks the
    /// hunks it overlaps, and one covering the whole buffer picks every hunk.
    pub fn hunks_for_selection(
        self,
        selection: &DiffHunkSelection,
        buffer: &'a text::BufferSnapshot,
    ) -> Vec<DiffHunk> {
        let selection = self.selection_at_own_place(selection, buffer);
        self.select_hunks(
            &selection,
            self.hunks_intersecting_range(selection.buffer_range.clone(), buffer),
            buffer,
        )
    }

    /// [`Self::hunks_for_selection`] over the raw hunks, which ignore pending changes.
    pub fn raw_hunks_for_selection(
        self,
        selection: &DiffHunkSelection,
        buffer: &'a text::BufferSnapshot,
    ) -> Vec<DiffHunk> {
        let selection = self.selection_at_own_place(selection, buffer);
        self.select_hunks(
            &selection,
            self.raw_hunks_intersecting_range(selection.buffer_range.clone(), buffer),
            buffer,
        )
    }

    /// The selection, moved to where this diff puts the removal when another diff's removal made it.
    fn selection_at_own_place(
        self,
        selection: &DiffHunkSelection,
        buffer: &text::BufferSnapshot,
    ) -> DiffHunkSelection {
        let mut selection = selection.clone();
        if let Some(removal) =
            diff_projection::hunk_for_removal(self.parts(), &selection.buffer_range, buffer)
        {
            selection.buffer_range = removal.buffer_range.clone();
        }
        selection
    }

    fn select_hunks(
        self,
        selection: &DiffHunkSelection,
        hunks: impl Iterator<Item = DiffHunk>,
        buffer: &'a text::BufferSnapshot,
    ) -> Vec<DiffHunk> {
        // Without a whitespace mode no two hunks of one diff touch, and a selection made from
        // another diff's hunk, such as Stage from the uncommitted diff, must reach every hunk of
        // this diff inside it to stage the rest of a partly staged hunk.
        if self.mode == WhitespaceDiffMode::None
            || (selection.buffer_range.start.is_min() && selection.buffer_range.end.is_max())
        {
            return hunks.collect();
        }
        let selection_offset = selection.buffer_range.to_offset(buffer);
        let is_selected_hunk = |hunk: &DiffHunk| {
            hunk.buffer_range.to_offset(buffer) == selection_offset
                && hunk.diff_base_byte_range == selection.diff_base_byte_range
        };
        // The raw hunks decide, so a selected hunk whose change is pending
        // still keeps the selection from reaching its neighbors.
        if self
            .raw_hunks_intersecting_range(selection.buffer_range.clone(), buffer)
            .any(|hunk| is_selected_hunk(&hunk))
        {
            return hunks.filter(is_selected_hunk).collect();
        }
        hunks
            .filter(|hunk| {
                let hunk_offset = hunk.buffer_range.to_offset(buffer);
                // A selection made from a deletion this diff does not hold acts only on
                // deletions, so it never reaches a modified hunk around its position. Any
                // other selection reaches the deletions inside it, such as an unstaged deletion
                // inside a partly staged hunk.
                let reaches_hunk = selection.diff_base_byte_range.is_empty()
                    || !selection_offset.is_empty()
                    || hunk_offset.is_empty();
                reaches_hunk && ranges_overlap(&hunk_offset, &selection_offset)
            })
            .collect()
    }

    pub fn hunks_intersecting_base_text_range(
        self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.diff_base_byte_range.end < range.start;
            let after_end = summary.diff_base_byte_range.start > range.end;
            !before_start && !after_end
        };
        self.hunks_intersecting_range_impl(filter, main_buffer)
    }

    pub fn hunks_intersecting_base_text_range_rev(
        self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.diff_base_byte_range.end.cmp(&range.start).is_lt();
            let after_end = summary.diff_base_byte_range.start.cmp(&range.end).is_gt();
            !before_start && !after_end
        };
        self.hunks_intersecting_range_rev_impl(filter, main_buffer)
    }

    pub fn hunks(
        self,
        buffer_snapshot: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_intersecting_range(
            Anchor::min_max_range_for_buffer(buffer_snapshot.remote_id()),
            buffer_snapshot,
        )
    }

    pub fn hunks_in_row_range(
        self,
        range: Range<u32>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let start = buffer.anchor_before(Point::new(range.start, 0));
        let end = buffer.anchor_after(Point::new(range.end, 0));
        self.hunks_intersecting_range(start..end, buffer)
    }

    pub fn range_to_hunk_range(
        self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
    ) -> (Option<Range<Anchor>>, Option<Range<usize>>) {
        let first_hunk = self.hunks_intersecting_range(range.clone(), buffer).next();
        let last_hunk = self.hunks_intersecting_range_rev(range, buffer).next();
        let range = first_hunk
            .as_ref()
            .zip(last_hunk.as_ref())
            .map(|(first, last)| first.buffer_range.start..last.buffer_range.end);
        let base_text_range = first_hunk
            .zip(last_hunk)
            .map(|(first, last)| first.diff_base_byte_range.start..last.diff_base_byte_range.end);
        (range, base_text_range)
    }
}

impl<'a> DiffView<'a> {
    pub(crate) fn parts(self) -> ViewParts<'a> {
        ViewParts {
            mode: self.mode,
            base_text: &self.snapshot.base_text,
            base_text_exists: self.snapshot.base_text_exists,
            diffed_buffer: &self.snapshot.buffer_snapshot,
            exact_hunks: &self.snapshot.hunks,
            visible_hunks: self.visible_hunks(),
            alignment_hunks: self.alignment_hunks(),
            regrouped_hunks: self
                .snapshot
                .mode_diff(self.mode)
                .map(|entry| &entry.regrouped_hunks),
        }
    }

    /// See [`BufferDiffSnapshot::base_text_range_for_buffer_range`].
    pub fn base_text_range_for_buffer_range(
        self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
    ) -> Range<usize> {
        diff_projection::base_text_range_for_buffer_range(self.parts(), range, buffer)
    }

    /// Returns a patch mapping the provided main buffer snapshot to the base text of this diff.
    ///
    /// The returned patch is guaranteed to be accurate for all main buffer points in the provided range,
    /// but not necessarily for points outside that range.
    pub fn patch_for_buffer_range(
        self,
        range: RangeInclusive<Point>,
        buffer: &text::BufferSnapshot,
    ) -> Patch<Point> {
        diff_projection::patch_for_buffer_range(self.parts(), range, buffer)
    }

    /// Returns a patch mapping the base text of this diff to the provided main buffer snapshot.
    ///
    /// The returned patch is guaranteed to be accurate for all base text points in the provided range,
    /// but not necessarily for points outside that range.
    pub fn patch_for_base_text_range(
        self,
        range: RangeInclusive<Point>,
        buffer: &text::BufferSnapshot,
    ) -> Patch<Point> {
        diff_projection::patch_for_base_text_range(self.parts(), range, buffer)
    }

    pub fn buffer_point_to_base_text_range(
        self,
        point: Point,
        buffer: &text::BufferSnapshot,
    ) -> Range<Point> {
        diff_projection::buffer_point_to_base_text_range(self.parts(), point, buffer)
    }

    pub fn buffer_point_to_base_text_point(
        self,
        point: Point,
        buffer: &text::BufferSnapshot,
    ) -> Point {
        diff_projection::buffer_point_to_base_text_point(self.parts(), point, buffer)
    }

    pub fn base_text_point_to_buffer_point(
        self,
        point: Point,
        buffer: &text::BufferSnapshot,
    ) -> Point {
        diff_projection::base_text_point_to_buffer_point(self.parts(), point, buffer)
    }
}

impl BufferDiffSnapshot {
    // Compute the edits to apply to the index, and the resulting pending hunks,
    // for a stage or unstage operation on the uncommitted diff.
    pub fn compute_uncommitted_index_edits(
        &self,
        unstaged_diff: &Self,
        stage: bool,
        hunks: &[DiffHunk],
        buffer: &text::BufferSnapshot,
        file_exists: bool,
    ) -> (Option<Vec<(Range<usize>, Arc<str>)>>, Vec<PendingHunk>) {
        IndexEditRequest {
            uncommitted: self.view(WhitespaceDiffFilter::Disabled),
            unstaged: unstaged_diff.view(WhitespaceDiffFilter::Disabled),
            hunks,
            buffer,
            stage,
            file_exists,
        }
        .compute()
    }
}

/// One stage or unstage of uncommitted hunks. The views choose the hunks.
/// Under a whitespace mode, the edits place their text through that mode's
/// aligned rows of both diffs; with no mode, through the exact diff.
#[derive(Clone, Copy)]
pub struct IndexEditRequest<'a> {
    pub uncommitted: DiffView<'a>,
    pub unstaged: DiffView<'a>,
    pub hunks: &'a [DiffHunk],
    pub buffer: &'a text::BufferSnapshot,
    pub stage: bool,
    pub file_exists: bool,
}

impl IndexEditRequest<'_> {
    pub fn compute(self) -> (Option<Vec<(Range<usize>, Arc<str>)>>, Vec<PendingHunk>) {
        index_edits::compute_uncommitted_index_edits(
            self.uncommitted.parts(),
            self.unstaged.parts(),
            self.stage,
            self.hunks,
            self.buffer,
            self.file_exists,
        )
    }
}

/// The views of an uncommitted diff and its unstaged diff that an index write acts through, or
/// `WhitespaceModePending` while either diff lacks the hunks `filter` asks for, or the two resolve
/// it to different modes: the edits would then follow hunks the view does not show.
pub fn ready_views<'a>(
    uncommitted: &'a BufferDiffSnapshot,
    unstaged: &'a BufferDiffSnapshot,
    filter: WhitespaceDiffFilter,
) -> Result<(DiffView<'a>, DiffView<'a>), WhitespaceModePending> {
    let uncommitted = uncommitted.view(filter);
    let unstaged = unstaged.view(filter);
    if uncommitted.pairs_with(unstaged) {
        Ok((uncommitted, unstaged))
    } else {
        Err(WhitespaceModePending)
    }
}

fn union_optional_anchor_ranges(
    target: &mut Option<Range<Anchor>>,
    addition: Option<Range<Anchor>>,
    buffer: &text::BufferSnapshot,
) {
    let Some(addition) = addition else {
        return;
    };
    if let Some(target) = target.as_mut() {
        target.start = *target.start.min(&addition.start, buffer);
        target.end = *target.end.max(&addition.end, buffer);
    } else {
        *target = Some(addition);
    }
}

fn union_optional_byte_ranges(target: &mut Option<Range<usize>>, addition: Option<Range<usize>>) {
    let Some(addition) = addition else {
        return;
    };
    if let Some(target) = target.as_mut() {
        target.start = target.start.min(addition.start);
        target.end = target.end.max(addition.end);
    } else {
        *target = Some(addition);
    }
}

/// The staged status an editor with no whitespace filtering shows: the one
/// secondary hunk the cursor lands on decides it, and a hunk that ends where
/// the primary hunk starts still counts as overlapping. A whitespace mode has
/// to walk further, because it can hide every hunk between the two.
fn secondary_status_without_whitespace_filter(
    secondary_hunk: &InternalDiffHunk,
    buffer: &text::BufferSnapshot,
    start_point: Point,
    end_point: Point,
) -> DiffHunkSecondaryStatus {
    let mut secondary_range = secondary_hunk.buffer_range.to_point(buffer);
    if secondary_range.end.column > 0 {
        secondary_range.end.row += 1;
        secondary_range.end.column = 0;
    }
    if secondary_range.is_empty() && secondary_hunk.diff_base_byte_range.is_empty() {
        DiffHunkSecondaryStatus::NoSecondaryHunk
    } else if secondary_range == (start_point..end_point) {
        DiffHunkSecondaryStatus::HasSecondaryHunk
    } else if secondary_range.start <= end_point {
        DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk
    } else {
        DiffHunkSecondaryStatus::NoSecondaryHunk
    }
}

impl<'a> DiffView<'a> {
    fn hunks_intersecting_range_impl(
        self,
        filter: impl 'a + Fn(&DiffHunkSummary) -> bool,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let anchor_iter = self
            .visible_hunks()
            .filter::<_, DiffHunkSummary>(buffer, filter)
            .flat_map(move |hunk| {
                [
                    (
                        hunk.buffer_range.start,
                        (
                            hunk.buffer_range.start,
                            hunk.diff_base_byte_range.start,
                            hunk,
                        ),
                    ),
                    (
                        hunk.buffer_range.end,
                        (hunk.buffer_range.end, hunk.diff_base_byte_range.end, hunk),
                    ),
                ]
            });

        let mut pending_hunks_cursor = self
            .snapshot
            .pending_hunks
            .cursor::<DiffHunkSummary>(buffer);
        pending_hunks_cursor.next();

        let effective_mode = self.mode;
        let filter_is_off = effective_mode == WhitespaceDiffMode::None;
        let secondary_view = self
            .snapshot
            .secondary_diff
            .as_deref()
            .map(|secondary| secondary.view(self.filter));
        let mut secondary_cursor = secondary_view.map(|secondary_view| {
            let mut cursor = secondary_view
                .visible_hunks()
                .cursor::<DiffHunkSummary>(buffer);
            cursor.next();
            cursor
        });

        let max_point = buffer.max_point();
        let mut summaries = buffer.summaries_for_anchors_with_payload::<Point, _, _>(anchor_iter);
        iter::from_fn(move || {
            loop {
                let (start_point, (start_anchor, start_base, hunk)) = summaries.next()?;
                let (mut end_point, (mut end_anchor, end_base, _)) = summaries.next()?;

                let base_word_diffs = hunk.base_word_diffs.clone();
                let buffer_word_diffs = hunk.buffer_word_diffs.clone();

                if !start_anchor.is_valid(buffer) {
                    continue;
                }

                if end_point.column > 0 && end_point < max_point {
                    end_point.row += 1;
                    end_point.column = 0;
                    end_anchor = buffer.anchor_before(end_point);
                }

                let mut secondary_status = DiffHunkSecondaryStatus::NoSecondaryHunk;

                let mut has_pending = false;
                if start_anchor
                    .cmp(&pending_hunks_cursor.start().buffer_range.start, buffer)
                    .is_gt()
                {
                    pending_hunks_cursor.seek_forward(&start_anchor, Bias::Left);
                }

                let mut suppress_hunk = false;
                let mut pending_probe = pending_hunks_cursor.clone();
                while let Some(pending_hunk) = pending_probe.item() {
                    if pending_hunk
                        .buffer_range
                        .start
                        .cmp(&start_anchor, buffer)
                        .is_gt()
                    {
                        break;
                    }
                    let mut pending_range = pending_hunk.buffer_range.to_point(buffer);
                    if pending_range.end.column > 0 {
                        pending_range.end.row += 1;
                        pending_range.end.column = 0;
                    }

                    let base_range_matches = !pending_range.is_empty()
                        || (pending_hunk.buffer_range.start.is_min()
                            && pending_hunk.buffer_range.end.is_max())
                        || pending_hunk.diff_base_byte_range == (start_base..end_base);

                    if pending_range == (start_point..end_point)
                        && base_range_matches
                        && !buffer.has_edits_since_in_range(
                            &pending_hunk.buffer_version,
                            start_anchor..end_anchor,
                        )
                    {
                        match pending_hunk.sense {
                            PendingSense::SetSecondaryStatus { stage } => {
                                has_pending = true;
                                secondary_status = if stage {
                                    DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
                                } else {
                                    DiffHunkSecondaryStatus::SecondaryHunkAdditionPending
                                };
                            }
                            PendingSense::Suppress => {
                                suppress_hunk = true;
                            }
                        }
                        break;
                    }
                    pending_probe.next();
                }
                if suppress_hunk {
                    continue;
                }

                let is_unstaged_removal = !has_pending
                    && secondary_view.is_some_and(|secondary_view| {
                        diff_projection::hunk_for_removal(
                            secondary_view.parts(),
                            &(start_anchor..end_anchor),
                            buffer,
                        )
                        .is_some()
                    });
                if is_unstaged_removal {
                    secondary_status = DiffHunkSecondaryStatus::HasSecondaryHunk;
                } else if let (Some(secondary_cursor), false) =
                    (secondary_cursor.as_mut(), has_pending)
                {
                    if start_anchor
                        .cmp(&secondary_cursor.start().buffer_range.start, buffer)
                        .is_gt()
                    {
                        secondary_cursor.seek_forward(&start_anchor, Bias::Left);
                    }

                    let primary_is_empty = start_point == end_point;
                    // The mode that also ignores empty lines keeps an empty hunk apart from a
                    // neighbor it touches, so that acting on one never acts on the other. There, a
                    // secondary hunk that only touches this hunk's edge is the neighbor's, so it
                    // must not count as overlapping this one.
                    let allow_boundary_touch =
                        effective_mode != WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;
                    let mut secondary_probe = secondary_cursor.clone();
                    while let Some(secondary_hunk) = secondary_probe.item() {
                        if filter_is_off {
                            secondary_status = secondary_status_without_whitespace_filter(
                                secondary_hunk,
                                buffer,
                                start_point,
                                end_point,
                            );
                            break;
                        }
                        let mut secondary_range = secondary_hunk.buffer_range.to_point(buffer);
                        if secondary_range.end.column > 0 && secondary_range.end < max_point {
                            secondary_range.end.row += 1;
                            secondary_range.end.column = 0;
                        }
                        if secondary_range.is_empty()
                            && secondary_hunk.diff_base_byte_range.is_empty()
                        {
                            secondary_probe.next();
                            continue;
                        }
                        if secondary_range.end < start_point {
                            secondary_probe.next();
                            *secondary_cursor = secondary_probe.clone();
                            continue;
                        }
                        if primary_is_empty {
                            if secondary_range.is_empty() {
                                if secondary_range.start < start_point {
                                    secondary_probe.next();
                                    continue;
                                }
                                if secondary_range.start == start_point {
                                    secondary_status = DiffHunkSecondaryStatus::HasSecondaryHunk;
                                }
                                break;
                            }
                            if secondary_range.end < start_point
                                || (!allow_boundary_touch && secondary_range.end == start_point)
                            {
                                secondary_probe.next();
                                continue;
                            }
                            let overlaps = if allow_boundary_touch {
                                secondary_range.start <= start_point
                                    && start_point <= secondary_range.end
                            } else {
                                secondary_range.start < start_point
                                    && start_point < secondary_range.end
                            };
                            if overlaps {
                                secondary_status =
                                    DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk;
                            }
                            break;
                        } else if secondary_range.is_empty() {
                            if secondary_range.start < start_point
                                || (!allow_boundary_touch && secondary_range.start == start_point)
                            {
                                secondary_probe.next();
                                continue;
                            }
                            let overlaps = if allow_boundary_touch {
                                secondary_range.start <= end_point
                            } else {
                                secondary_range.start < end_point
                            };
                            if overlaps {
                                secondary_status =
                                    DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk;
                            }
                            break;
                        } else {
                            if secondary_range.end <= start_point {
                                secondary_probe.next();
                                continue;
                            }
                            if secondary_range == (start_point..end_point) {
                                secondary_status = DiffHunkSecondaryStatus::HasSecondaryHunk;
                            } else if secondary_range.start < end_point {
                                secondary_status =
                                    DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk;
                            }
                            break;
                        }
                    }
                }

                return Some(DiffHunk {
                    range: start_point..end_point,
                    diff_base_byte_range: start_base..end_base,
                    buffer_range: start_anchor..end_anchor,
                    base_word_diffs,
                    buffer_word_diffs,
                    secondary_status,
                });
            }
        })
    }

    fn hunks_intersecting_range_rev_impl(
        self,
        filter: impl 'a + Fn(&DiffHunkSummary) -> bool,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let mut cursor = self
            .visible_hunks()
            .filter::<_, DiffHunkSummary>(buffer, filter);

        iter::from_fn(move || {
            cursor.prev();

            let hunk = cursor.item()?;
            let range = hunk.buffer_range.to_point(buffer);

            Some(DiffHunk {
                range,
                diff_base_byte_range: hunk.diff_base_byte_range.clone(),
                buffer_range: hunk.buffer_range.clone(),
                // The secondary status is not used by callers of this method.
                secondary_status: DiffHunkSecondaryStatus::NoSecondaryHunk,
                base_word_diffs: hunk.base_word_diffs.clone(),
                buffer_word_diffs: hunk.buffer_word_diffs.clone(),
            })
        })
    }
}

/// The settings a snapshot was computed under, which a settings-driven
/// recalculation changes without changing any text version.
#[derive(PartialEq)]
struct SnapshotSettings {
    settings: DiffSettings,
    language_id: Option<LanguageId>,
}

fn build_diff_options(
    file: Option<&Arc<dyn language::File>>,
    language: Option<LanguageName>,
    language_scope: Option<language::LanguageScope>,
    cx: &App,
) -> ResolvedDiffOptions {
    #[cfg(any(test, feature = "test-support"))]
    {
        if !cx.has_global::<settings::SettingsStore>() {
            return ResolvedDiffOptions {
                settings: DiffSettings {
                    whitespace_diff_mode: WhitespaceDiffMode::None,
                    word_diff_enabled: true,
                },
                language_scope,
            };
        }
    }

    let settings = LanguageSettings::resolve_for_file(file, language.as_ref(), cx);
    ResolvedDiffOptions {
        settings: DiffSettings {
            whitespace_diff_mode: settings.whitespace_diff_mode,
            word_diff_enabled: settings.word_diff_enabled,
        },
        language_scope,
    }
}

fn compute_hunks(
    diff_base: Option<(Arc<str>, Rope)>,
    buffer: &text::BufferSnapshot,
    diff_options: Option<DiffOptions>,
) -> SumTree<InternalDiffHunk> {
    let mut tree = SumTree::new(buffer);

    if let Some((diff_base, diff_base_rope)) = diff_base {
        let buffer_text = buffer.as_rope().to_string();

        // A common case in Zed is that the empty buffer is represented as just a newline,
        // but if we just compute a naive diff you get a "preserved" line in the middle,
        // which is a bit odd.
        if buffer_text == "\n" && diff_base.ends_with("\n") && diff_base.len() > 1 {
            tree.push(
                InternalDiffHunk {
                    buffer_range: buffer.anchor_before(0)..buffer.anchor_before(0),
                    diff_base_byte_range: 0..diff_base.len() - 1,
                    diff_base_point_range: Point::new(0, 0)
                        ..diff_base_rope.offset_to_point(diff_base.len() - 1),
                    base_word_diffs: Vec::default(),
                    buffer_word_diffs: Vec::default(),
                },
                buffer,
            );
            return tree;
        }

        let diff = diff_lines(diff_base.as_ref(), buffer_text.as_str());
        let mut sink = HunkSink::new(&diff_base, &diff_base_rope, buffer, diff_options.as_ref());
        for hunk in diff.hunks() {
            sink.process_change(hunk.before, hunk.after);
        }
        for hunk in sink.finish() {
            tree.push(hunk, buffer);
        }
    } else {
        tree.push(
            InternalDiffHunk {
                buffer_range: Anchor::min_max_range_for_buffer(buffer.remote_id()),
                diff_base_byte_range: 0..0,
                diff_base_point_range: Point::new(0, 0)..Point::new(0, 0),
                base_word_diffs: Vec::default(),
                buffer_word_diffs: Vec::default(),
            },
            buffer,
        );
    }

    tree
}

fn diff_lines(base_text: &str, buffer_text: &str) -> Diff {
    let input = InternedInput::new(lines(base_text), lines(buffer_text));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    // Canonicalize the placement of ambiguous hunks (git's slider/indent
    // heuristic). Without this, diffs of the same buffer against different
    // base texts (e.g. HEAD vs index) can anchor the same logical change at
    // different rows, and code that correlates hunks across those diffs
    // misbehaves: hunks render as staged when they aren't, and staging or
    // unstaging them corrupts the index.
    diff.postprocess_lines(&input);
    diff
}

/// Returns the changed rows of `base_text` and `buffer_text`, with the same hunks as a [`BufferDiff`].
pub fn changed_row_ranges(base_text: &str, buffer_text: &str) -> Vec<(Range<u32>, Range<u32>)> {
    diff_lines(base_text, buffer_text)
        .hunks()
        .map(|hunk| (hunk.before, hunk.after))
        .collect()
}

fn compare_hunks(
    new_hunks: &SumTree<InternalDiffHunk>,
    old_hunks: &SumTree<InternalDiffHunk>,
    old_snapshot: &text::BufferSnapshot,
    new_snapshot: &text::BufferSnapshot,
    old_base_text: &text::BufferSnapshot,
    new_base_text: &text::BufferSnapshot,
) -> DiffChanged {
    let mut new_cursor = new_hunks.cursor::<()>(new_snapshot);
    let mut old_cursor = old_hunks.cursor::<()>(new_snapshot);
    old_cursor.next();
    new_cursor.next();
    let mut start = None;
    let mut end = None;
    let mut base_text_start: Option<Anchor> = None;
    let mut base_text_end: Option<Anchor> = None;

    let mut last_unchanged_new_hunk_end: Option<text::Anchor> = None;
    let mut has_changes = false;
    let mut extended_end_candidate: Option<text::Anchor> = None;
    let base_text_changed = old_base_text.remote_id() != new_base_text.remote_id()
        || new_base_text
            .version()
            .changed_since(old_base_text.version());

    loop {
        match (new_cursor.item(), old_cursor.item()) {
            (Some(new_hunk), Some(old_hunk)) => {
                match new_hunk
                    .buffer_range
                    .start
                    .cmp(&old_hunk.buffer_range.start, new_snapshot)
                {
                    Ordering::Less => {
                        has_changes = true;
                        extended_end_candidate = None;
                        start.get_or_insert(new_hunk.buffer_range.start);
                        base_text_start.get_or_insert(
                            new_base_text.anchor_before(new_hunk.diff_base_byte_range.start),
                        );
                        end.replace(new_hunk.buffer_range.end);
                        let new_diff_range_end =
                            new_base_text.anchor_after(new_hunk.diff_base_byte_range.end);
                        if base_text_end.is_none_or(|base_text_end| {
                            new_diff_range_end
                                .cmp(&base_text_end, &new_base_text)
                                .is_gt()
                        }) {
                            base_text_end = Some(new_diff_range_end)
                        }
                        new_cursor.next();
                    }
                    Ordering::Equal => {
                        let base_text_differs = base_text_changed
                            && !old_base_text
                                .chars_for_range(old_hunk.diff_base_byte_range.clone())
                                .eq(new_base_text
                                    .chars_for_range(new_hunk.diff_base_byte_range.clone()));
                        if new_hunk != old_hunk
                            || new_hunk.base_word_diffs != old_hunk.base_word_diffs
                            || new_hunk.buffer_word_diffs != old_hunk.buffer_word_diffs
                            || base_text_differs
                        {
                            has_changes = true;
                            extended_end_candidate = None;
                            start.get_or_insert(new_hunk.buffer_range.start);
                            base_text_start.get_or_insert(
                                new_base_text.anchor_before(new_hunk.diff_base_byte_range.start),
                            );
                            if old_hunk
                                .buffer_range
                                .end
                                .cmp(&new_hunk.buffer_range.end, new_snapshot)
                                .is_ge()
                            {
                                end.replace(old_hunk.buffer_range.end);
                            } else {
                                end.replace(new_hunk.buffer_range.end);
                            }

                            let old_hunk_diff_base_range_end =
                                old_base_text.anchor_after(old_hunk.diff_base_byte_range.end);
                            let new_hunk_diff_base_range_end =
                                new_base_text.anchor_after(new_hunk.diff_base_byte_range.end);

                            base_text_end.replace(
                                *old_hunk_diff_base_range_end
                                    .max(&new_hunk_diff_base_range_end, new_base_text),
                            );
                        } else {
                            if !has_changes {
                                last_unchanged_new_hunk_end = Some(new_hunk.buffer_range.end);
                            } else if extended_end_candidate.is_none() {
                                extended_end_candidate = Some(new_hunk.buffer_range.start);
                            }
                        }

                        new_cursor.next();
                        old_cursor.next();
                    }
                    Ordering::Greater => {
                        has_changes = true;
                        extended_end_candidate = None;
                        start.get_or_insert(old_hunk.buffer_range.start);
                        base_text_start.get_or_insert(
                            old_base_text.anchor_after(old_hunk.diff_base_byte_range.start),
                        );
                        end.replace(old_hunk.buffer_range.end);
                        let old_diff_range_end =
                            old_base_text.anchor_after(old_hunk.diff_base_byte_range.end);
                        if base_text_end.is_none_or(|base_text_end| {
                            old_diff_range_end
                                .cmp(&base_text_end, new_base_text)
                                .is_gt()
                        }) {
                            base_text_end = Some(old_diff_range_end)
                        }
                        old_cursor.next();
                    }
                }
            }
            (Some(new_hunk), None) => {
                has_changes = true;
                extended_end_candidate = None;
                start.get_or_insert(new_hunk.buffer_range.start);
                base_text_start
                    .get_or_insert(new_base_text.anchor_after(new_hunk.diff_base_byte_range.start));
                if end.is_none_or(|end| end.cmp(&new_hunk.buffer_range.end, &new_snapshot).is_le())
                {
                    end.replace(new_hunk.buffer_range.end);
                }
                let new_base_text_end =
                    new_base_text.anchor_after(new_hunk.diff_base_byte_range.end);
                if base_text_end.is_none_or(|base_text_end| {
                    new_base_text_end.cmp(&base_text_end, new_base_text).is_gt()
                }) {
                    base_text_end = Some(new_base_text_end)
                }
                new_cursor.next();
            }
            (None, Some(old_hunk)) => {
                has_changes = true;
                extended_end_candidate = None;
                start.get_or_insert(old_hunk.buffer_range.start);
                base_text_start
                    .get_or_insert(old_base_text.anchor_after(old_hunk.diff_base_byte_range.start));
                if end.is_none_or(|end| end.cmp(&old_hunk.buffer_range.end, &new_snapshot).is_le())
                {
                    end.replace(old_hunk.buffer_range.end);
                }
                let old_base_text_end =
                    old_base_text.anchor_after(old_hunk.diff_base_byte_range.end);
                if base_text_end.is_none_or(|base_text_end| {
                    old_base_text_end.cmp(&base_text_end, new_base_text).is_gt()
                }) {
                    base_text_end = Some(old_base_text_end);
                }
                old_cursor.next();
            }
            (None, None) => break,
        }
    }

    let changed_range = start.zip(end).map(|(start, end)| start..end);
    let base_text_changed_range = base_text_start
        .zip(base_text_end)
        .map(|(start, end)| (start..end).to_offset(new_base_text));

    let extended_range = if has_changes && let Some(changed_range) = changed_range.clone() {
        let extended_start = *last_unchanged_new_hunk_end
            .unwrap_or(text::Anchor::min_for_buffer(new_snapshot.remote_id()))
            .min(&changed_range.start, new_snapshot);
        let extended_start = new_snapshot
            .anchored_edits_since_in_range::<usize>(
                &old_snapshot.version(),
                extended_start..changed_range.start,
            )
            .map(|(_, anchors)| anchors.start)
            .min_by(|a, b| a.cmp(b, new_snapshot))
            .unwrap_or(changed_range.start);

        let extended_end = *extended_end_candidate
            .unwrap_or(text::Anchor::max_for_buffer(new_snapshot.remote_id()))
            .max(&changed_range.end, new_snapshot);
        let extended_end = new_snapshot
            .anchored_edits_since_in_range::<usize>(
                &old_snapshot.version(),
                changed_range.end..extended_end,
            )
            .map(|(_, anchors)| anchors.end)
            .max_by(|a, b| a.cmp(b, new_snapshot))
            .unwrap_or(changed_range.end);

        Some(extended_start..extended_end)
    } else {
        None
    };

    DiffChanged {
        changed_range,
        base_text_changed_range,
        extended_range,
        base_text_changed: false,
    }
}

impl std::fmt::Debug for BufferDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufferChangeSet")
            .field("buffer_id", &self.buffer_id)
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub struct DiffChanged {
    pub changed_range: Option<Range<text::Anchor>>,
    pub base_text_changed_range: Option<Range<usize>>,
    pub extended_range: Option<Range<text::Anchor>>,
    pub base_text_changed: bool,
}

#[derive(Clone, Debug)]
pub enum BufferDiffEvent {
    BaseTextChanged,
    DiffChanged(DiffChanged),
    /// A viewer changed the whitespace mode it shows this diff in. No hunk changed, so a listener
    /// showing the diff in another mode has nothing to redo; one that derives what it shows from
    /// the viewer's mode, such as the excerpts of a view of changes only, reads that mode again. A
    /// viewer brings itself up to date when it sets its mode, since it would otherwise redo the
    /// whole diff once for each of its viewers.
    ViewerWhitespaceFilterChanged,
}

impl EventEmitter<BufferDiffEvent> for BufferDiff {}

impl BufferDiff {
    pub fn new(
        buffer: &text::BufferSnapshot,
        language: Option<Arc<Language>>,
        language_registry: Option<Arc<LanguageRegistry>>,
        cx: &mut App,
    ) -> Self {
        let base_text = cx.new(|cx| {
            let mut base_buffer = language::Buffer::local("", cx);
            base_buffer.set_capability(Capability::ReadOnly, cx);
            if let Some(language_registry) = language_registry {
                base_buffer.set_language_registry(language_registry);
            }
            base_buffer.set_language_async(language, cx);
            base_buffer
        });

        BufferDiff {
            buffer_id: buffer.remote_id(),
            base_text_buffer: base_text,
            file: None,
            diff_snapshot: None,
            buffer_snapshot: buffer.clone(),
            secondary_diff: None,
            operations: None,
            viewers: Viewers::default(),
            settings_language: None,
            diff_changed_events: 0,
            secondary_events: SecondaryEvents::default(),
        }
    }

    pub fn new_with_base_text_buffer(
        buffer: &text::BufferSnapshot,
        base_text_buffer: Entity<language::Buffer>,
        _cx: &mut App,
    ) -> Self {
        BufferDiff {
            buffer_id: buffer.remote_id(),
            base_text_buffer,
            file: None,
            diff_snapshot: None,
            buffer_snapshot: buffer.clone(),
            secondary_diff: None,
            operations: None,
            viewers: Viewers::default(),
            settings_language: None,
            diff_changed_events: 0,
            secondary_events: SecondaryEvents::default(),
        }
    }

    pub fn set_file(&mut self, file: Option<Arc<dyn language::File>>) {
        self.file = file;
    }

    /// The language whose settings apply when the base text has none, as for an index text buffer
    /// that is not highlighted. Keeps a diff and its secondary resolving the same whitespace mode.
    pub fn set_settings_language(&mut self, language: Option<Arc<Language>>) {
        self.settings_language = language;
    }

    /// The whitespace mode the settings give this diff's file, which a
    /// recalculation diffs it with, resolved as [`Self::update_diff`] does.
    pub fn settings_whitespace_diff_mode(&self, cx: &App) -> WhitespaceDiffMode {
        let base_text = self.base_text_buffer.read(cx);
        let language = base_text
            .language()
            .or(self.settings_language.as_ref())
            .map(|language| language.name());
        let file = self.file.as_ref().or_else(|| base_text.file());
        LanguageSettings::resolve_for_file(file, language.as_ref(), cx).whitespace_diff_mode
    }

    pub fn new_unchanged(
        buffer: &text::BufferSnapshot,
        language: Option<Arc<Language>>,
        language_registry: Option<Arc<LanguageRegistry>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let base_text = buffer.text();
        let base_text = cx.new(|cx| {
            let mut base_buffer = language::Buffer::local(base_text, cx);
            base_buffer.set_capability(Capability::ReadOnly, cx);
            if let Some(language_registry) = language_registry {
                base_buffer.set_language_registry(language_registry);
            }
            base_buffer.set_language_async(language, cx);
            base_buffer
        });

        let base_text_snapshot = base_text.read(cx).snapshot();

        let diff_snapshot = BufferDiffSnapshot {
            hunks: SumTree::new(buffer),
            computation: DiffComputation::exact(
                base_text_snapshot.language().map(|language| language.id()),
            ),
            pending_hunks: SumTree::new(buffer),
            base_text: base_text_snapshot,
            base_text_exists: true,
            buffer_snapshot: buffer.clone(),
            secondary_diff: None,
        };

        BufferDiff {
            buffer_id: buffer.remote_id(),
            base_text_buffer: base_text,
            file: None,
            diff_snapshot: Some(diff_snapshot),
            buffer_snapshot: buffer.clone(),
            secondary_diff: None,
            operations: None,
            viewers: Viewers::default(),
            settings_language: None,
            diff_changed_events: 0,
            secondary_events: SecondaryEvents::default(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn new_with_base_text(
        base_text: &str,
        buffer: &text::BufferSnapshot,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = BufferDiff::new(buffer, None, None, cx);
        this.set_operations(Arc::new(TestDiffOperations));
        let mut base_text = base_text.to_owned();
        text::LineEnding::normalize(&mut base_text);
        let base_text_buffer = cx.new(|cx| {
            let mut buffer = language::Buffer::local(base_text, cx);
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer
        });
        let base_text = base_text_buffer.read(cx).snapshot();
        this.base_text_buffer = base_text_buffer;
        let update = cx.foreground_executor().block_on(this.update_diff(
            buffer.clone(),
            &base_text,
            Some(Arc::from(base_text.text())),
            cx,
        ));
        this.set_snapshot(update, cx);
        this
    }

    /// Hunk staging statuses read the secondary diff, so every listener of
    /// this diff must hear about a change that only the secondary diff has.
    pub fn set_secondary_diff(&mut self, diff: Entity<BufferDiff>, cx: &mut Context<Self>) {
        self.secondary_events.heard = diff.read(cx).diff_changed_events;
        self.secondary_events.reported = None;
        self.secondary_events._subscription = Some(cx.subscribe(&diff, |this, _, event, cx| {
            let BufferDiffEvent::DiffChanged(DiffChanged { changed_range, .. }) = event else {
                return;
            };
            // Events arrive in emission order, so this count is the event's
            // number among the secondary diff's events.
            this.secondary_events.heard += 1;
            // In a filtered view, the secondary diff can settle alone, such as when another view
            // shows it in a mode of its own, which changes the secondary statuses this diff
            // reports. A regular editor's two diffs only ever update together, so its listeners
            // hear of a secondary change from this diff's own update, as on main.
            if this.secondary_events.reported == Some(this.secondary_events.heard)
                || !this.has_filtered_viewer()
            {
                return;
            }
            let (Some(secondary_changed_range), Some(snapshot)) =
                (changed_range, &this.diff_snapshot)
            else {
                return;
            };
            let (hunk_range, base_range) = snapshot.hunk_ranges_for_secondary_change(
                secondary_changed_range.clone(),
                &this.buffer_snapshot,
            );
            if hunk_range.is_some() {
                this.emit_diff_changed(
                    DiffChanged {
                        changed_range: hunk_range.clone(),
                        base_text_changed_range: base_range,
                        extended_range: hunk_range,
                        base_text_changed: false,
                    },
                    cx,
                );
            }
        }));
        self.secondary_diff = Some(diff);
    }

    fn emit_diff_changed(&mut self, diff_changed: DiffChanged, cx: &mut Context<Self>) {
        self.diff_changed_events += 1;
        cx.emit(BufferDiffEvent::DiffChanged(diff_changed));
    }

    pub fn set_operations(&mut self, operations: Arc<dyn DiffOperations>) {
        self.operations = Some(operations);
    }

    pub fn operations(&self) -> Option<Arc<dyn DiffOperations>> {
        self.operations.clone()
    }

    pub fn secondary_diff(&self) -> Option<Entity<BufferDiff>> {
        self.secondary_diff.clone()
    }

    pub fn clear_pending_hunks(&mut self, cx: &mut Context<Self>) {
        let Some(diff_snapshot) = &mut self.diff_snapshot else {
            return;
        };
        let Some((first, last)) = diff_snapshot
            .pending_hunks
            .first()
            .zip(diff_snapshot.pending_hunks.last())
        else {
            return;
        };
        let changed_range = first.buffer_range.start..last.buffer_range.end;
        let base_text_changed_range =
            first.diff_base_byte_range.start..last.diff_base_byte_range.end;
        let buffer = diff_snapshot.buffer_snapshot.clone();
        diff_snapshot.pending_hunks = SumTree::new(&buffer);
        self.emit_diff_changed(
            DiffChanged {
                changed_range: Some(changed_range.clone()),
                base_text_changed_range: Some(base_text_changed_range),
                extended_range: Some(changed_range),
                base_text_changed: false,
            },
            cx,
        );
    }

    /// Installs optimistic pending hunks in this diff, merging them with any
    /// existing pending hunks (newest wins on overlap) and emitting a
    /// `DiffChanged` covering both the new hunks and any existing pending hunks
    /// they replace. `hunks` must be sorted by `buffer_range.start` and
    /// non-overlapping.
    ///
    /// `buffer` must be a current snapshot of this diff's main buffer: the
    /// incoming hunks carry anchors minted from the current buffer, which this
    /// diff's internal snapshot (from the last settled recalculation) may not
    /// have observed yet.
    pub fn set_pending_hunks(
        &mut self,
        hunks: &[PendingHunk],
        buffer: &text::BufferSnapshot,
        cx: &mut Context<Self>,
    ) {
        if hunks.is_empty() {
            return;
        }
        let Some(diff_snapshot) = self.diff_snapshot.as_mut() else {
            return;
        };

        let mut new_pending = SumTree::new(buffer);
        let mut old = diff_snapshot
            .pending_hunks
            .cursor::<DiffHunkSummary>(buffer);
        let mut changed_start: Option<Anchor> = None;
        let mut changed_end: Option<Anchor> = None;
        let mut base_start = usize::MAX;
        let mut base_end = 0usize;
        let mut extend_changed_range = |buffer_range: &Range<Anchor>, base_range: &Range<usize>| {
            changed_start = Some(changed_start.map_or(buffer_range.start, |start| {
                *start.min(&buffer_range.start, buffer)
            }));
            changed_end = Some(
                changed_end.map_or(buffer_range.end, |end| *end.max(&buffer_range.end, buffer)),
            );
            base_start = base_start.min(base_range.start);
            base_end = base_end.max(base_range.end);
        };
        for hunk in hunks {
            let preceding = old.slice(&hunk.buffer_range.start, Bias::Left);
            new_pending.append(preceding, buffer);

            let hunk_offsets = hunk.buffer_range.to_offset(buffer);
            let hunk_is_whole_buffer =
                hunk.buffer_range.start.is_min() && hunk.buffer_range.end.is_max();

            // Drop only truly overlapping existing pending hunks while keeping
            // non-overlapping adjacent touching hunks in sorted order, and fold
            // dropped ranges into `changed_range` so views repaint their extent.
            while let Some(old_hunk) = old.item() {
                let old_offsets = old_hunk.buffer_range.to_offset(buffer);
                let old_is_whole_buffer =
                    old_hunk.buffer_range.start.is_min() && old_hunk.buffer_range.end.is_max();

                if !old_is_whole_buffer
                    && !hunk_is_whole_buffer
                    && old_offsets.start > hunk_offsets.end
                {
                    break;
                }

                let overlaps = old_is_whole_buffer
                    || hunk_is_whole_buffer
                    || if old_offsets.is_empty() && hunk_offsets.is_empty() {
                        old_offsets.start == hunk_offsets.start
                            && (old_hunk.diff_base_byte_range == hunk.diff_base_byte_range
                                || ranges_overlap(
                                    &old_hunk.diff_base_byte_range,
                                    &hunk.diff_base_byte_range,
                                ))
                    } else {
                        ranges_overlap(&old_offsets, &hunk_offsets)
                    };

                if overlaps {
                    extend_changed_range(&old_hunk.buffer_range, &old_hunk.diff_base_byte_range);
                    old.next();
                    continue;
                }

                let old_sort_key = (
                    old_offsets.start,
                    old_offsets.end,
                    old_hunk.diff_base_byte_range.start,
                );
                let hunk_sort_key = (
                    hunk_offsets.start,
                    hunk_offsets.end,
                    hunk.diff_base_byte_range.start,
                );
                if old_sort_key < hunk_sort_key {
                    new_pending.push(old_hunk.clone(), buffer);
                    old.next();
                } else {
                    break;
                }
            }

            extend_changed_range(&hunk.buffer_range, &hunk.diff_base_byte_range);
            new_pending.push(hunk.clone(), buffer);
        }
        new_pending.append(old.suffix(), buffer);
        drop(old);
        diff_snapshot.pending_hunks = new_pending;

        if let (Some(start), Some(end)) = (changed_start, changed_end) {
            let changed_range = Some(start..end);
            self.emit_diff_changed(
                DiffChanged {
                    changed_range: changed_range.clone(),
                    base_text_changed_range: Some(base_start..base_end),
                    extended_range: changed_range,
                    base_text_changed: false,
                },
                cx,
            );
        }
    }

    /// Optimistically marks every stageable (resp. unstageable) hunk in this diff
    /// as staging (resp. unstaging). Used by whole-file staging from the git
    /// panel, where the actual index change is performed by `git add`/`reset`
    /// rather than the optimistic index patch.
    pub fn mark_all_hunks_pending(
        &mut self,
        stage: bool,
        buffer: &text::BufferSnapshot,
        cx: &mut Context<Self>,
    ) {
        let sense = PendingSense::SetSecondaryStatus { stage };
        let version = buffer.version().clone();
        let snapshot = self.snapshot(cx);
        let full_range = Anchor::min_max_range_for_buffer(buffer.remote_id());
        let mut hunks: Vec<PendingHunk> = snapshot
            .active_whitespace_modes()
            .into_iter()
            .flat_map(|mode| {
                snapshot
                    .view(WhitespaceDiffFilter::Override(mode))
                    .hunks_intersecting_range(full_range.clone(), buffer)
                    .filter(|hunk| {
                        !((stage
                            && hunk.secondary_status == DiffHunkSecondaryStatus::NoSecondaryHunk)
                            || (!stage
                                && hunk.secondary_status
                                    == DiffHunkSecondaryStatus::HasSecondaryHunk))
                    })
                    .map(|hunk| {
                        PendingHunk::new(
                            hunk.buffer_range,
                            hunk.diff_base_byte_range,
                            version.clone(),
                            sense,
                        )
                    })
            })
            .collect();
        hunks.sort_by_key(|hunk| {
            (
                hunk.buffer_range.start.to_offset(buffer),
                hunk.buffer_range.end.to_offset(buffer),
                hunk.diff_base_byte_range.start,
                hunk.diff_base_byte_range.end,
            )
        });
        hunks.dedup_by(|a, b| {
            a.buffer_range == b.buffer_range && a.diff_base_byte_range == b.diff_base_byte_range
        });
        self.set_pending_hunks(&hunks, buffer, cx);
    }

    pub fn suppress_all_hunks_pending(
        &mut self,
        buffer: &text::BufferSnapshot,
        cx: &mut Context<Self>,
    ) {
        let version = buffer.version().clone();
        let snapshot = self.snapshot(cx);
        let full_range = Anchor::min_max_range_for_buffer(buffer.remote_id());
        let mut hunks: Vec<PendingHunk> = snapshot
            .active_whitespace_modes()
            .into_iter()
            .flat_map(|mode| {
                snapshot
                    .view(WhitespaceDiffFilter::Override(mode))
                    .raw_hunks_intersecting_range(full_range.clone(), buffer)
                    .map(|hunk| {
                        PendingHunk::new(
                            hunk.buffer_range,
                            hunk.diff_base_byte_range,
                            version.clone(),
                            PendingSense::Suppress,
                        )
                    })
            })
            .collect();
        hunks.sort_by_key(|hunk| {
            (
                hunk.buffer_range.start.to_offset(buffer),
                hunk.buffer_range.end.to_offset(buffer),
                hunk.diff_base_byte_range.start,
                hunk.diff_base_byte_range.end,
            )
        });
        hunks.dedup_by(|a, b| {
            a.buffer_range == b.buffer_range && a.diff_base_byte_range == b.diff_base_byte_range
        });
        self.set_pending_hunks(&hunks, buffer, cx);
    }

    /// Computes the index-text edits for unstaging the given staged (HEAD-vs-index)
    /// hunks. `index_buffer` is this diff's main buffer (the index text). The
    /// returned edits are in index coordinates.
    pub fn unstage_staged_hunks(
        &self,
        hunks: &[DiffHunk],
        index_buffer: &text::BufferSnapshot,
    ) -> Option<Vec<(Range<usize>, Arc<str>)>> {
        let Some(diff_snapshot) = self.diff_snapshot.as_ref() else {
            return Some(Vec::new());
        };
        index_edits::unstage_staged_hunks(
            diff_snapshot.view(WhitespaceDiffFilter::Disabled).parts(),
            hunks,
            index_buffer,
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn stage_or_unstage_hunks(
        &mut self,
        stage: bool,
        hunks: &[DiffHunk],
        buffer: &text::BufferSnapshot,
        file_exists: bool,
        cx: &mut Context<Self>,
    ) -> Option<Rope> {
        let secondary_diff = self.secondary_diff.clone()?;
        let unstaged_diff_snapshot = secondary_diff.read_with(cx, |secondary_diff, _cx| {
            secondary_diff.diff_snapshot.clone()
        })?;
        let diff_snapshot = self.diff_snapshot.clone()?;
        let (edits, pending) = diff_snapshot.compute_uncommitted_index_edits(
            &unstaged_diff_snapshot,
            stage,
            hunks,
            buffer,
            file_exists,
        );
        self.set_pending_hunks(&pending, buffer, cx);
        edits.map(|edits| {
            let mut index_text = unstaged_diff_snapshot.base_text.as_rope().clone();
            for (old_range, replacement_text) in edits.iter().rev() {
                index_text.replace(old_range.clone(), replacement_text);
            }
            index_text
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn stage_or_unstage_all_hunks(
        &mut self,
        stage: bool,
        buffer: &text::BufferSnapshot,
        file_exists: bool,
        cx: &mut Context<Self>,
    ) -> Option<Rope> {
        let hunks = self
            .snapshot(cx)
            .hunks_intersecting_range(Anchor::min_max_range_for_buffer(buffer.remote_id()), buffer)
            .collect::<Vec<_>>();
        self.stage_or_unstage_hunks(stage, &hunks, buffer, file_exists, cx)
    }

    pub fn update_diff(
        &self,
        buffer: text::BufferSnapshot,
        base_text_snapshot: &language::BufferSnapshot,
        base_text: Option<Arc<str>>,
        cx: &App,
    ) -> Task<BufferDiffUpdate> {
        let base_text = base_text.map(|t| text::LineEnding::normalize_arc(t));
        debug_assert_eq!(
            base_text.as_deref().unwrap_or_default(),
            &base_text_snapshot.text()
        );
        debug_assert_eq!(
            base_text_snapshot.remote_id(),
            self.base_text_buffer.read(cx).remote_id()
        );

        let language = base_text_snapshot
            .language()
            .or(self.settings_language.as_ref());
        let file = self.file.as_ref().or_else(|| base_text_snapshot.file());
        let diff_options = build_diff_options(
            file,
            language.map(|l| l.name()),
            language.map(|l| l.default_scope()),
            cx,
        );
        let raw_word_diff_options = diff_options
            .with_whitespace_diff_mode(WhitespaceDiffMode::None)
            .word_diff_options();
        let settings = diff_options.settings;
        let language_id = language.map(|language| language.id());
        let requested_modes = self.requested_whitespace_modes(settings.whitespace_diff_mode);
        let buffer_snapshot = buffer.clone();
        let base_text_snapshot = base_text_snapshot.clone();
        let base_text_exists = base_text.is_some();
        let (unchanged_hunks, unchanged_mode_diffs) = self
            .diff_snapshot
            .as_ref()
            .filter(|diff_snapshot| {
                diff_snapshot.base_text_exists == base_text_exists
                    && diff_snapshot.base_text.version() == base_text_snapshot.version()
                    && diff_snapshot.buffer_snapshot.version() == buffer_snapshot.version()
                    && diff_snapshot.word_diff_enabled() == settings.word_diff_enabled
                    && diff_snapshot.computation.language_id == language_id
            })
            .map(|diff_snapshot| {
                (
                    Some(diff_snapshot.hunks.clone()),
                    diff_snapshot.computation.mode_diffs.clone(),
                )
            })
            .unwrap_or((None, Vec::new()));

        cx.background_executor().spawn(async move {
            let hunks = if let Some(unchanged_hunks) = unchanged_hunks {
                unchanged_hunks
            } else if let Some(base_text) = base_text.as_ref() {
                compute_hunks(
                    Some((base_text.clone(), base_text_snapshot.as_rope().clone())),
                    &buffer,
                    raw_word_diff_options,
                )
            } else {
                compute_hunks(None, &buffer, raw_word_diff_options)
            };

            let mode_diffs = requested_modes
                .into_iter()
                .filter_map(|mode| {
                    if let Some(cached) =
                        unchanged_mode_diffs.iter().find(|entry| entry.mode == mode)
                    {
                        return Some(cached.clone());
                    }
                    if !base_text_exists {
                        return Some(WhitespaceModeDiff {
                            mode,
                            whitespace_hunks: hunks.clone(),
                            alignment_hunks: hunks.clone(),
                            regrouped_hunks: SumTree::new(&buffer),
                        });
                    }
                    if hunks.is_empty() {
                        return Some(WhitespaceModeDiff {
                            mode,
                            whitespace_hunks: SumTree::new(&buffer),
                            alignment_hunks: SumTree::new(&buffer),
                            regrouped_hunks: SumTree::new(&buffer),
                        });
                    }
                    let base_text = base_text.as_ref()?;
                    Some(compute_whitespace_and_alignment_hunks(
                        base_text,
                        base_text_snapshot.as_rope(),
                        &buffer,
                        &diff_options.with_whitespace_diff_mode(mode),
                    ))
                })
                .collect();

            BufferDiffUpdate {
                hunks,
                computation: DiffComputation {
                    settings,
                    language_id,
                    mode_diffs,
                },
                base_text: base_text_snapshot,
                base_text_exists,
                buffer_snapshot,
            }
        })
    }

    /// Records the filter `viewer` shows this diff with. The diff computes
    /// only the modes its viewers ask for: a forced mode, or the settings mode
    /// for a viewer that follows settings. `Disabled` drops the viewer.
    pub fn set_viewer_whitespace_filter(
        &mut self,
        viewer: AnyWeakEntity,
        filter: WhitespaceDiffFilter,
        cx: &mut Context<Self>,
    ) {
        if let Some(secondary_diff) = self.secondary_diff.clone() {
            secondary_diff.update(cx, |secondary_diff, _| {
                secondary_diff.store_viewer_filter(viewer.clone(), filter);
            });
        }
        let previous_filter = self.store_viewer_filter(viewer, filter);
        self.viewers.reconciles_modes |= filter.is_enabled() || previous_filter.is_enabled();
        if previous_filter != filter {
            cx.emit(BufferDiffEvent::ViewerWhitespaceFilterChanged);
        }
        self.reconcile_viewer_modes(cx);
    }

    fn has_filtered_viewer(&self) -> bool {
        self.viewers
            .filters
            .values()
            .any(|(viewer, _)| viewer.upgrade().is_some())
    }

    fn store_viewer_filter(
        &mut self,
        viewer: AnyWeakEntity,
        filter: WhitespaceDiffFilter,
    ) -> WhitespaceDiffFilter {
        self.viewers
            .filters
            .retain(|_, (viewer, _)| viewer.upgrade().is_some());
        let previous = self
            .viewers
            .filters
            .get(&viewer.entity_id())
            .map(|(_, filter)| *filter)
            .unwrap_or_default();
        if filter.is_enabled() {
            self.viewers
                .filters
                .insert(viewer.entity_id(), (viewer, filter));
        } else {
            self.viewers.filters.remove(&viewer.entity_id());
        }
        previous
    }

    fn snapshot_has_requested_modes(&self) -> bool {
        let Some(snapshot) = self.diff_snapshot.as_ref() else {
            return true;
        };
        let requested = self.requested_whitespace_modes(snapshot.whitespace_diff_mode());
        requested
            .iter()
            .all(|mode| snapshot.has_whitespace_diff_mode(*mode))
            && snapshot
                .stored_modes()
                .all(|mode| requested.contains(&mode))
    }

    fn snapshot_settings(&self) -> Option<SnapshotSettings> {
        self.diff_snapshot
            .as_ref()
            .map(|snapshot| SnapshotSettings {
                settings: snapshot.computation.settings,
                language_id: snapshot.computation.language_id,
            })
    }

    /// Whether no recalculation has landed since `settings` was read, so the
    /// update, computed from the inputs at that time, is still the newest.
    fn update_is_newest(
        &self,
        update: &BufferDiffUpdate,
        settings: Option<SnapshotSettings>,
    ) -> bool {
        self.diff_snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.buffer_snapshot.version() == update.buffer_snapshot.version()
                && snapshot.base_text.version() == update.base_text.version()
        }) && self.snapshot_settings() == settings
    }

    fn update_for_current_inputs(&self, cx: &App) -> Task<BufferDiffUpdate> {
        let base_text = self.base_text(cx);
        self.update_diff(
            self.buffer_snapshot.clone(),
            &base_text,
            self.base_text_exists().then(|| Arc::from(base_text.text())),
            cx,
        )
    }

    /// Recalculates until the snapshot holds a diff for every mode a viewer requested, so a
    /// viewer's mode survives recalculations that were already in flight when it was set. Called
    /// after every applied snapshot and whenever such an update is discarded as outdated.
    ///
    /// The secondary diff is recalculated with this one and applied first,
    /// so listeners never see the two diffs in different modes.
    fn reconcile_viewer_modes(&mut self, cx: &mut Context<Self>) {
        if !self.viewers.reconciles_modes || self.diff_snapshot.is_none() {
            return;
        }
        let secondary_diff = self
            .secondary_diff
            .clone()
            .filter(|secondary| secondary.read(cx).diff_snapshot.is_some());
        let secondary_satisfied = secondary_diff
            .as_ref()
            .is_none_or(|secondary| secondary.read(cx).snapshot_has_requested_modes());
        if secondary_satisfied && self.snapshot_has_requested_modes() {
            return;
        }

        let settings = self.snapshot_settings();
        let secondary_settings = secondary_diff
            .as_ref()
            .and_then(|secondary| secondary.read(cx).snapshot_settings());
        let update = self.update_for_current_inputs(cx);
        let secondary_update = secondary_diff
            .as_ref()
            .map(|secondary| secondary.read(cx).update_for_current_inputs(cx));
        self.viewers.recalculate_modes_task = cx.spawn(async move |this, cx| {
            let update = update.await;
            let secondary_update = match secondary_update {
                Some(secondary_update) => Some(secondary_update.await),
                None => None,
            };
            this.update(cx, |this, cx| {
                let secondary_current = match (&secondary_diff, &secondary_update) {
                    (Some(secondary), Some(secondary_update)) => secondary
                        .read(cx)
                        .update_is_newest(secondary_update, secondary_settings),
                    _ => true,
                };
                if !this.update_is_newest(&update, settings) || !secondary_current {
                    this.reconcile_viewer_modes(cx);
                    return;
                }
                let secondary_changed_range = secondary_diff.zip(secondary_update).and_then(
                    |(secondary, secondary_update)| {
                        secondary.update(cx, |secondary, cx| {
                            secondary.set_snapshot_with_secondary(secondary_update, None, false, cx)
                        })
                    },
                );
                this.set_snapshot_with_secondary(update, secondary_changed_range, false, cx);
            })
            .log_err();
        });
    }

    /// The modes the live viewers show, each once, with a viewer that follows
    /// settings asking for `settings_mode`.
    fn requested_whitespace_modes(
        &self,
        settings_mode: WhitespaceDiffMode,
    ) -> Vec<WhitespaceDiffMode> {
        let mut modes = Vec::new();
        for (viewer, filter) in self.viewers.filters.values() {
            let mode = filter.effective_mode(settings_mode);
            if viewer.upgrade().is_some()
                && mode != WhitespaceDiffMode::None
                && !modes.contains(&mode)
            {
                modes.push(mode);
            }
        }
        modes
    }

    /// `secondary_diff_change` is the range the secondary diff's latest
    /// `set_snapshot_with_secondary` returned, when both diffs are updated together. This diff
    /// reports that change in its own `DiffChanged`, and its subscription to the secondary diff
    /// then skips that event, so listeners redo their work once per update rather than twice.
    pub fn set_snapshot_with_secondary(
        &mut self,
        update: BufferDiffUpdate,
        secondary_diff_change: Option<Range<Anchor>>,
        clear_pending_hunks: bool,
        cx: &mut Context<Self>,
    ) -> Option<Range<Anchor>> {
        log::debug!("set snapshot with secondary {secondary_diff_change:?}");

        let BufferDiffUpdate {
            hunks: new_hunks,
            computation: new_computation,
            base_text: new_base_text,
            base_text_exists: new_base_text_exists,
            buffer_snapshot: new_buffer_snapshot,
        } = update;
        let buffer = &new_buffer_snapshot;
        let old_snapshot = self
            .diff_snapshot
            .clone()
            .unwrap_or_else(|| BufferDiffSnapshot {
                hunks: SumTree::new(buffer),
                computation: DiffComputation::exact(None),
                pending_hunks: SumTree::new(buffer),
                base_text: new_base_text.clone(),
                base_text_exists: false,
                buffer_snapshot: new_buffer_snapshot.clone(),
                secondary_diff: None,
            });
        let mut new_snapshot = BufferDiffSnapshot {
            hunks: new_hunks.clone(),
            computation: new_computation,
            base_text: new_base_text.clone(),
            base_text_exists: new_base_text_exists,
            buffer_snapshot: new_buffer_snapshot.clone(),
            pending_hunks: old_snapshot.pending_hunks.clone(),
            secondary_diff: None,
        };

        let old_base_text_exists = old_snapshot.base_text_exists;
        let old_buffer_snapshot = &old_snapshot.buffer_snapshot;
        let old_base_text = &old_snapshot.base_text;
        let base_text_changed = old_base_text_exists != new_base_text_exists
            || (new_base_text_exists
                && (old_base_text.remote_id() != new_base_text.remote_id()
                    || new_base_text
                        .version()
                        .changed_since(old_base_text.version())));
        let DiffChanged {
            mut changed_range,
            mut base_text_changed_range,
            mut extended_range,
            base_text_changed: _,
        } = match (old_base_text_exists, new_base_text_exists) {
            (false, false) if self.diff_snapshot.is_some() => DiffChanged::default(),
            (true, true) => {
                let mut diff_changed = compare_hunks(
                    &new_hunks,
                    &old_snapshot.hunks,
                    old_buffer_snapshot,
                    buffer,
                    old_base_text,
                    &new_base_text,
                );
                let mut non_raw_modes = old_snapshot.stored_modes().collect::<Vec<_>>();
                for mode in new_snapshot.stored_modes() {
                    if !non_raw_modes.contains(&mode) {
                        non_raw_modes.push(mode);
                    }
                }
                for mode in non_raw_modes {
                    let whitespace_changed = compare_hunks(
                        new_snapshot.active_hunks_for_mode(mode),
                        old_snapshot.active_hunks_for_mode(mode),
                        old_buffer_snapshot,
                        buffer,
                        old_base_text,
                        &new_base_text,
                    );
                    union_optional_anchor_ranges(
                        &mut diff_changed.changed_range,
                        whitespace_changed.changed_range,
                        buffer,
                    );
                    union_optional_byte_ranges(
                        &mut diff_changed.base_text_changed_range,
                        whitespace_changed.base_text_changed_range,
                    );
                    union_optional_anchor_ranges(
                        &mut diff_changed.extended_range,
                        whitespace_changed.extended_range,
                        buffer,
                    );
                    if !old_snapshot.has_whitespace_diff_mode(mode)
                        && old_snapshot.whitespace_diff_mode() != WhitespaceDiffMode::None
                        && old_snapshot
                            .has_whitespace_diff_mode(old_snapshot.whitespace_diff_mode())
                    {
                        let cross_mode_changed = compare_hunks(
                            new_snapshot.active_hunks_for_mode(mode),
                            old_snapshot.active_hunks_for_mode(old_snapshot.whitespace_diff_mode()),
                            old_buffer_snapshot,
                            buffer,
                            old_base_text,
                            &new_base_text,
                        );
                        union_optional_anchor_ranges(
                            &mut diff_changed.changed_range,
                            cross_mode_changed.changed_range,
                            buffer,
                        );
                        union_optional_byte_ranges(
                            &mut diff_changed.base_text_changed_range,
                            cross_mode_changed.base_text_changed_range,
                        );
                        union_optional_anchor_ranges(
                            &mut diff_changed.extended_range,
                            cross_mode_changed.extended_range,
                            buffer,
                        );
                    }
                }
                diff_changed
            }
            _ => {
                let full_range = text::Anchor::min_max_range_for_buffer(self.buffer_id);
                let full_base_range = 0..new_base_text.len();
                DiffChanged {
                    changed_range: Some(full_range.clone()),
                    base_text_changed_range: Some(full_base_range),
                    extended_range: Some(full_range),
                    base_text_changed: false,
                }
            }
        };

        if base_text_changed || clear_pending_hunks {
            if let Some((first, last)) = old_snapshot
                .pending_hunks
                .first()
                .zip(old_snapshot.pending_hunks.last())
            {
                let pending_range = first.buffer_range.start..last.buffer_range.end;
                let pending_base_range =
                    first.diff_base_byte_range.start..last.diff_base_byte_range.end;
                union_optional_anchor_ranges(
                    &mut changed_range,
                    Some(pending_range.clone()),
                    buffer,
                );
                union_optional_byte_ranges(&mut base_text_changed_range, Some(pending_base_range));
                union_optional_anchor_ranges(&mut extended_range, Some(pending_range), buffer);
            }
            new_snapshot.pending_hunks = SumTree::new(buffer);
        }

        if let Some(secondary_changed_range) = secondary_diff_change {
            for snapshot in [&old_snapshot, &new_snapshot] {
                let (hunk_range, base_range) = snapshot
                    .hunk_ranges_for_secondary_change(secondary_changed_range.clone(), buffer);
                union_optional_anchor_ranges(&mut changed_range, hunk_range.clone(), buffer);
                union_optional_byte_ranges(&mut base_text_changed_range, base_range);
                union_optional_anchor_ranges(&mut extended_range, hunk_range, buffer);
            }
            self.secondary_events.reported = self
                .secondary_diff
                .as_ref()
                .map(|secondary_diff| secondary_diff.read(cx).diff_changed_events);
        }

        self.diff_snapshot = Some(new_snapshot);
        self.buffer_snapshot = new_buffer_snapshot;

        let result = DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range,
            base_text_changed,
        };
        if result.base_text_changed {
            cx.emit(BufferDiffEvent::BaseTextChanged);
        }
        let changed_range = result.changed_range.clone();
        self.emit_diff_changed(result, cx);
        self.reconcile_viewer_modes(cx);
        changed_range
    }

    pub fn set_snapshot(
        &mut self,
        new_state: BufferDiffUpdate,
        cx: &mut Context<Self>,
    ) -> Option<Range<Anchor>> {
        self.set_snapshot_with_secondary(new_state, None, false, cx)
    }

    pub fn base_text(&self, cx: &App) -> language::BufferSnapshot {
        self.base_text_buffer.read(cx).snapshot()
    }

    pub fn base_text_exists(&self) -> bool {
        self.diff_snapshot
            .as_ref()
            .is_some_and(|diff_snapshot| diff_snapshot.base_text_exists)
    }

    pub fn changed_row_counts(&self) -> (u32, u32) {
        self.diff_snapshot
            .as_ref()
            .map_or((0, 0), |diff_snapshot| diff_snapshot.changed_row_counts())
    }

    pub fn snapshot(&self, cx: &App) -> BufferDiffSnapshot {
        let mut snapshot = self.diff_snapshot.clone().unwrap_or_else(|| {
            let base_text = self.base_text_buffer.read(cx).snapshot();
            BufferDiffSnapshot {
                hunks: SumTree::new(&self.buffer_snapshot),
                computation: DiffComputation::exact(None),
                pending_hunks: SumTree::new(&self.buffer_snapshot),
                base_text,
                base_text_exists: false,
                buffer_snapshot: self.buffer_snapshot.clone(),
                secondary_diff: None,
            }
        });
        snapshot.secondary_diff = self.secondary_diff.as_ref().map(|diff| {
            debug_assert!(diff.read(cx).secondary_diff.is_none());
            Arc::new(diff.read(cx).snapshot(cx))
        });
        snapshot
    }

    /// Used in cases where the change set isn't derived from git.
    ///
    /// Dropping the returned task cancels the update, leaving the diff
    /// unchanged. Calls must not overlap; to re-run this when the buffer or
    /// base text changes, store the task somewhere that the next call will
    /// overwrite, so that the previous call is cancelled.
    pub fn set_base_text(
        &mut self,
        base_text: Option<Arc<str>>,
        buffer: text::BufferSnapshot,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let base_text_exists = base_text.is_some();
            let base_text = base_text.unwrap_or_default();
            let Some(base_text_diff) = this
                .update(cx, |this, cx| {
                    this.base_text_buffer.update(cx, |base_text_buffer, cx| {
                        base_text_buffer.diff(base_text.clone(), cx)
                    })
                })
                .log_err()
            else {
                return;
            };
            let base_text_diff = base_text_diff.await;
            let Some(edited_base_text) = this
                .update(cx, |this, cx| {
                    if this.base_text_buffer.read(cx).version() != base_text_diff.base_version {
                        log::warn!("dropping concurrent diff update");
                        debug_panic!("incorrect concurrent call to set_base_text");
                        return None;
                    }
                    let edited_base_text =
                        this.base_text_buffer.update(cx, |base_text_buffer, cx| {
                            base_text_buffer.set_line_ending(base_text_diff.line_ending, cx);
                            assert!(base_text_buffer.version() == base_text_diff.base_version);
                            base_text_buffer.snapshot_with_edits(base_text_diff.edits, cx)
                        });
                    Some(edited_base_text)
                })
                .log_err()
                .flatten()
            else {
                return;
            };
            let edited_base_text = edited_base_text.await;
            let base_text_snapshot = edited_base_text.snapshot().clone();
            let Some(state) = this
                .update(cx, |this, cx| {
                    this.update_diff(
                        buffer.clone(),
                        &base_text_snapshot,
                        base_text_exists.then(|| base_text.clone()),
                        cx,
                    )
                })
                .log_err()
            else {
                return;
            };
            let state = state.await;
            this.update(cx, |this, cx| {
                if &this.base_text_buffer.read(cx).version() != edited_base_text.base_version() {
                    log::warn!("dropping concurrent diff update");
                    debug_panic!("incorrect concurrent call to set_base_text");
                    return;
                }

                this.base_text_buffer.update(cx, |base_text_buffer, cx| {
                    base_text_buffer.fast_forward(edited_base_text, cx)
                });
                this.set_snapshot(state, cx);
            })
            .log_err();
        })
    }

    pub fn base_text_string(&self, _cx: &App) -> Option<String> {
        self.diff_snapshot.as_ref().and_then(|diff_snapshot| {
            if diff_snapshot.base_text_exists {
                Some(diff_snapshot.base_text.text())
            } else {
                None
            }
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn recalculate_diff_sync(&mut self, buffer: &text::BufferSnapshot, cx: &mut Context<Self>) {
        let base_text = self.base_text(cx);
        let fut = self.update_diff(
            buffer.clone(),
            &base_text,
            self.base_text_exists().then(|| Arc::from(base_text.text())),
            cx,
        );
        let fg_executor = cx.foreground_executor().clone();
        let snapshot = fg_executor.block_on(fut);
        let _changed_range = self.set_snapshot(snapshot, cx);
    }

    pub fn base_text_buffer(&self) -> &Entity<language::Buffer> {
        &self.base_text_buffer
    }
}

#[cfg(any(test, feature = "test-support"))]
#[track_caller]
pub fn assert_hunks<ExpectedText, HunkIter>(
    diff_hunks: HunkIter,
    buffer: &text::BufferSnapshot,
    diff_base: &str,
    // Line range, deleted, added, status
    expected_hunks: &[(Range<u32>, ExpectedText, ExpectedText, DiffHunkStatus)],
) where
    HunkIter: Iterator<Item = DiffHunk>,
    ExpectedText: AsRef<str>,
{
    let actual_hunks = diff_hunks
        .map(|hunk| {
            (
                hunk.range.clone(),
                &diff_base[hunk.diff_base_byte_range.clone()],
                buffer
                    .text_for_range(hunk.range.clone())
                    .collect::<String>(),
                hunk.status(),
            )
        })
        .collect::<Vec<_>>();

    let expected_hunks: Vec<_> = expected_hunks
        .iter()
        .map(|(line_range, deleted_text, added_text, status)| {
            (
                Point::new(line_range.start, 0)..Point::new(line_range.end, 0),
                deleted_text.as_ref(),
                added_text.as_ref().to_string(),
                *status,
            )
        })
        .collect();

    pretty_assertions::assert_eq!(actual_hunks, expected_hunks);
}

#[cfg(any(test, feature = "test-support"))]
pub use random_whitespace_case::random_whitespace_diff_case;

#[cfg(any(test, feature = "test-support"))]
mod random_whitespace_case {
    use rand::{Rng as _, rngs::StdRng};

    /// The line shapes the whitespace modes disagree about: indentation, trailing
    /// whitespace, blank and whitespace-only lines, reflowed calls, accented and
    /// multibyte words, and non-breaking spaces beside ordinary ones.
    const LINES: &[&str] = &[
        "foo(a);\n",
        "    foo(a);\n",
        "foo(a);  \n",
        "\tfoo(a);\n",
        "foo( a );\n",
        "foo(b);\n",
        "\n",
        "   \n",
        "bar(x, y);\n",
        "bar(\n    x,\n    y\n);\n",
        "bar(x,\n  y);\n",
        "baz();\n",
        "  baz();\n",
        "qux\n",
        "q ux\n",
        "café = 1;\n",
        "let β = 2;\n",
        "a\u{a0}b\n",
        "a \u{a0}b\n",
        "café\u{a0}β = 3;  \n",
    ];

    /// A HEAD text made of the line shapes the whitespace modes disagree about, and a worktree
    /// text that changes it in the ways the modes are meant to see through, plus real content
    /// changes.
    pub fn random_whitespace_diff_case(rng: &mut StdRng) -> (String, String) {
        let line_count = rng.random_range(1..8);
        let head: String = (0..line_count).map(|_| random_line(rng)).collect();
        let worktree = mutate(rng, &head);
        (head, worktree)
    }

    fn random_line(rng: &mut StdRng) -> &'static str {
        LINES[rng.random_range(0..LINES.len())]
    }

    fn mutate(rng: &mut StdRng, text: &str) -> String {
        let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
        for _ in 0..rng.random_range(1..=5) {
            if lines.is_empty() {
                lines.push(random_line(rng).to_string());
                continue;
            }
            let index = rng.random_range(0..lines.len());
            match rng.random_range(0..9) {
                0 => lines[index] = format!("  {}", lines[index]),
                1 => lines[index] = lines[index].replace('\n', "  \n"),
                2 => lines.insert(index, random_line(rng).to_string()),
                3 => {
                    lines.remove(index);
                }
                4 => lines[index] = lines[index].replace(", ", ",\n  "),
                5 => lines[index] = lines[index].replace('a', "b"),
                6 => {
                    let trimmed = lines[index].trim_start().to_string();
                    lines[index] = if trimmed.is_empty() {
                        "\n".to_string()
                    } else {
                        trimmed
                    };
                }
                // A space added beside a non-breaking space is a formatting change
                // the ignore modes must see through; turning an ordinary space into
                // a non-breaking one is a content change they must keep.
                7 => lines[index] = lines[index].replace('\u{a0}', " \u{a0}"),
                _ => lines[index] = lines[index].replace(' ', "\u{a0}"),
            }
        }
        lines.concat()
    }
}

#[cfg(test)]
mod tests {
    use std::{fmt::Write as _, ops::RangeInclusive, sync::mpsc};

    use super::*;
    use gpui::TestAppContext;
    use pretty_assertions::{assert_eq, assert_ne};
    use rand::{Rng as _, rngs::StdRng};
    use text::{Buffer, BufferId, ReplicaId, Rope, ToPoint as _};
    use unindent::Unindent as _;
    use util::test::marked_text_ranges;

    #[ctor::ctor(unsafe)]
    fn init_logger() {
        zlog::init_test();
    }

    #[gpui::test]
    async fn test_buffer_diff_simple(cx: &mut gpui::TestAppContext) {
        let diff_base = "
            one
            two
            three
        "
        .unindent();

        let buffer_text = "
            one
            HELLO
            three
        "
        .unindent();

        let mut buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1).unwrap(), buffer_text);
        let mut diff = BufferDiffSnapshot::new_sync(&buffer, diff_base.clone(), cx);
        assert_hunks(
            diff.hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(buffer.remote_id()),
                &buffer,
            ),
            &buffer,
            &diff_base,
            &[(1..2, "two\n", "HELLO\n", DiffHunkStatus::modified_none())],
        );

        buffer.edit([(0..0, "point five\n")]);
        diff = BufferDiffSnapshot::new_sync(&buffer, diff_base.clone(), cx);
        assert_hunks(
            diff.hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(buffer.remote_id()),
                &buffer,
            ),
            &buffer,
            &diff_base,
            &[
                (0..1, "", "point five\n", DiffHunkStatus::added_none()),
                (2..3, "two\n", "HELLO\n", DiffHunkStatus::modified_none()),
            ],
        );

        diff = cx.update(|cx| BufferDiff::new(&buffer, None, None, cx).snapshot(cx));
        assert_hunks::<&str, _>(
            diff.hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(buffer.remote_id()),
                &buffer,
            ),
            &buffer,
            &diff_base,
            &[],
        );
    }

    #[gpui::test]
    async fn test_buffer_diff_with_secondary(cx: &mut gpui::TestAppContext) {
        let head_text = "
            zero
            one
            two
            three
            four
            five
            six
            seven
            eight
            nine
        "
        .unindent();

        let index_text = "
            zero
            one
            TWO
            three
            FOUR
            five
            six
            seven
            eight
            NINE
        "
        .unindent();

        let buffer_text = "
            zero
            one
            TWO
            three
            FOUR
            FIVE
            six
            SEVEN
            eight
            nine
        "
        .unindent();

        let buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1).unwrap(), buffer_text);
        let unstaged_diff = BufferDiffSnapshot::new_sync(&buffer, index_text, cx);
        let mut uncommitted_diff = BufferDiffSnapshot::new_sync(&buffer, head_text.clone(), cx);
        uncommitted_diff.secondary_diff = Some(Arc::new(unstaged_diff));

        let expected_hunks = vec![
            (2..3, "two\n", "TWO\n", DiffHunkStatus::modified_none()),
            (
                4..6,
                "four\nfive\n",
                "FOUR\nFIVE\n",
                DiffHunkStatus::modified(DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk),
            ),
            (
                7..8,
                "seven\n",
                "SEVEN\n",
                DiffHunkStatus::modified(DiffHunkSecondaryStatus::HasSecondaryHunk),
            ),
        ];

        assert_hunks(
            uncommitted_diff.hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(buffer.remote_id()),
                &buffer,
            ),
            &buffer,
            &head_text,
            &expected_hunks,
        );
    }

    #[gpui::test]
    async fn test_buffer_diff_range(cx: &mut TestAppContext) {
        let diff_base = "
            one
            two
            three
            four
            five
            six
            seven
            eight
            nine
            ten
        "
        .unindent();

        let buffer_text = "
            A
            one
            B
            two
            C
            three
            HELLO
            four
            five
            SIXTEEN
            seven
            eight
            WORLD
            nine

            ten

        "
        .unindent();

        let buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1).unwrap(), buffer_text);
        let diff = BufferDiffSnapshot::new_sync(buffer.snapshot(), diff_base.clone(), cx);
        assert_eq!(
            diff.hunks_intersecting_range(
                Anchor::min_max_range_for_buffer(buffer.remote_id()),
                &buffer
            )
            .count(),
            8
        );

        assert_hunks(
            diff.hunks_intersecting_range(
                buffer.anchor_before(Point::new(7, 0))..buffer.anchor_before(Point::new(12, 0)),
                &buffer,
            ),
            &buffer,
            &diff_base,
            &[
                (6..7, "", "HELLO\n", DiffHunkStatus::added_none()),
                (9..10, "six\n", "SIXTEEN\n", DiffHunkStatus::modified_none()),
                (12..13, "", "WORLD\n", DiffHunkStatus::added_none()),
            ],
        );
    }

    #[gpui::test]
    async fn test_stage_hunk(cx: &mut TestAppContext) {
        struct Example {
            name: &'static str,
            head_text: String,
            index_text: String,
            buffer_marked_text: String,
            final_index_text: String,
        }

        let table = [
            Example {
                name: "uncommitted hunk straddles end of unstaged hunk",
                head_text: "
                    one
                    two
                    three
                    four
                    five
                "
                .unindent(),
                index_text: "
                    one
                    TWO_HUNDRED
                    three
                    FOUR_HUNDRED
                    five
                "
                .unindent(),
                buffer_marked_text: "
                    ZERO
                    one
                    two
                    «THREE_HUNDRED
                    FOUR_HUNDRED»
                    five
                    SIX
                "
                .unindent(),
                final_index_text: "
                    one
                    two
                    THREE_HUNDRED
                    FOUR_HUNDRED
                    five
                "
                .unindent(),
            },
            Example {
                name: "uncommitted hunk straddles start of unstaged hunk",
                head_text: "
                    one
                    two
                    three
                    four
                    five
                "
                .unindent(),
                index_text: "
                    one
                    TWO_HUNDRED
                    three
                    FOUR_HUNDRED
                    five
                "
                .unindent(),
                buffer_marked_text: "
                    ZERO
                    one
                    «TWO_HUNDRED
                    THREE_HUNDRED»
                    four
                    five
                    SIX
                "
                .unindent(),
                final_index_text: "
                    one
                    TWO_HUNDRED
                    THREE_HUNDRED
                    four
                    five
                "
                .unindent(),
            },
            Example {
                name: "uncommitted hunk strictly contains unstaged hunks",
                head_text: "
                    one
                    two
                    three
                    four
                    five
                    six
                    seven
                "
                .unindent(),
                index_text: "
                    one
                    TWO
                    THREE
                    FOUR
                    FIVE
                    SIX
                    seven
                "
                .unindent(),
                buffer_marked_text: "
                    one
                    TWO
                    «THREE_HUNDRED
                    FOUR
                    FIVE_HUNDRED»
                    SIX
                    seven
                "
                .unindent(),
                final_index_text: "
                    one
                    TWO
                    THREE_HUNDRED
                    FOUR
                    FIVE_HUNDRED
                    SIX
                    seven
                "
                .unindent(),
            },
            Example {
                name: "uncommitted deletion hunk",
                head_text: "
                    one
                    two
                    three
                    four
                    five
                "
                .unindent(),
                index_text: "
                    one
                    two
                    three
                    four
                    five
                "
                .unindent(),
                buffer_marked_text: "
                    one
                    ˇfive
                "
                .unindent(),
                final_index_text: "
                    one
                    five
                "
                .unindent(),
            },
            Example {
                name: "one unstaged hunk that contains two uncommitted hunks",
                head_text: "
                    one
                    two

                    three
                    four
                "
                .unindent(),
                index_text: "
                    one
                    two
                    three
                    four
                "
                .unindent(),
                buffer_marked_text: "
                    «one

                    three // modified
                    four»
                "
                .unindent(),
                final_index_text: "
                    one

                    three // modified
                    four
                "
                .unindent(),
            },
            Example {
                name: "one uncommitted hunk that contains two unstaged hunks",
                head_text: "
                    one
                    two
                    three
                    four
                    five
                "
                .unindent(),
                index_text: "
                    ZERO
                    one
                    TWO
                    THREE
                    FOUR
                    five
                "
                .unindent(),
                buffer_marked_text: "
                    «one
                    TWO_HUNDRED
                    THREE
                    FOUR_HUNDRED
                    five»
                "
                .unindent(),
                final_index_text: "
                    ZERO
                    one
                    TWO_HUNDRED
                    THREE
                    FOUR_HUNDRED
                    five
                "
                .unindent(),
            },
        ];

        for example in table {
            let (buffer_text, ranges) = marked_text_ranges(&example.buffer_marked_text, false);
            let buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1).unwrap(), buffer_text);
            let hunk_range =
                buffer.anchor_before(ranges[0].start)..buffer.anchor_before(ranges[0].end);

            let unstaged_diff =
                cx.new(|cx| BufferDiff::new_with_base_text(&example.index_text, &buffer, cx));

            let uncommitted_diff = cx.new(|cx| {
                let mut diff = BufferDiff::new_with_base_text(&example.head_text, &buffer, cx);
                diff.set_secondary_diff(unstaged_diff, cx);
                diff
            });

            uncommitted_diff.update(cx, |diff, cx| {
                let hunks = diff
                    .snapshot(cx)
                    .hunks_intersecting_range(hunk_range.clone(), &buffer)
                    .collect::<Vec<_>>();
                for hunk in &hunks {
                    assert_ne!(
                        hunk.secondary_status,
                        DiffHunkSecondaryStatus::NoSecondaryHunk
                    )
                }

                let new_index_text = diff
                    .stage_or_unstage_hunks(true, &hunks, &buffer, true, cx)
                    .unwrap()
                    .to_string();

                let hunks = diff
                    .snapshot(cx)
                    .hunks_intersecting_range(hunk_range.clone(), &buffer)
                    .collect::<Vec<_>>();
                for hunk in &hunks {
                    assert_eq!(
                        hunk.secondary_status,
                        DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
                    )
                }

                pretty_assertions::assert_eq!(
                    new_index_text,
                    example.final_index_text,
                    "example: {}",
                    example.name
                );
            });
        }
    }

    #[gpui::test]
    async fn test_stage_all_with_nested_hunks(cx: &mut TestAppContext) {
        // This test reproduces a crash where staging all hunks would cause an underflow
        // when there's one large unstaged hunk containing multiple uncommitted hunks.
        let head_text = "
            aaa
            bbb
            ccc
            ddd
            eee
            fff
            ggg
            hhh
            iii
            jjj
            kkk
            lll
        "
        .unindent();

        let index_text = "
            aaa
            bbb
            CCC-index
            DDD-index
            EEE-index
            FFF-index
            GGG-index
            HHH-index
            III-index
            JJJ-index
            kkk
            lll
        "
        .unindent();

        let buffer_text = "
            aaa
            bbb
            ccc-modified
            ddd
            eee-modified
            fff
            ggg
            hhh-modified
            iii
            jjj
            kkk
            lll
        "
        .unindent();

        let buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1).unwrap(), buffer_text);

        let unstaged_diff = cx.new(|cx| BufferDiff::new_with_base_text(&index_text, &buffer, cx));
        let uncommitted_diff = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(&head_text, &buffer, cx);
            diff.set_secondary_diff(unstaged_diff, cx);
            diff
        });

        uncommitted_diff.update(cx, |diff, cx| {
            diff.stage_or_unstage_all_hunks(true, &buffer, true, cx);
        });
    }

    #[gpui::test]
    async fn test_stage_all_with_stale_buffer(cx: &mut TestAppContext) {
        // Regression test for ZED-5R2: when the buffer is edited after the diff is
        // computed but before staging, anchor positions shift while diff_base_byte_range
        // values don't. If the primary (HEAD) hunk extends past the unstaged (index)
        // hunk, an edit in the extension region shifts the primary hunk end without
        // shifting the unstaged hunk end. The overshoot calculation then produces an
        // index_end that exceeds index_text.len().
        //
        // Setup:
        //   HEAD:   "aaa\nbbb\nccc\n"  (primary hunk covers lines 1-2)
        //   Index:  "aaa\nbbb\nCCC\n"  (unstaged hunk covers line 1 only)
        //   Buffer: "aaa\nBBB\nCCC\n"  (both lines differ from HEAD)
        //
        // The primary hunk spans buffer offsets 4..12, but the unstaged hunk only
        // spans 4..8. The pending hunk extends 4 bytes past the unstaged hunk.
        // An edit at offset 9 (inside "CCC") shifts the primary hunk end from 12
        // to 13 but leaves the unstaged hunk end at 8, making index_end = 13 > 12.
        let head_text = "aaa\nbbb\nccc\n";
        let index_text = "aaa\nbbb\nCCC\n";
        let buffer_text = "aaa\nBBB\nCCC\n";

        let mut buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            buffer_text.to_string(),
        );

        let unstaged_diff = cx.new(|cx| BufferDiff::new_with_base_text(index_text, &buffer, cx));
        let uncommitted_diff = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(head_text, &buffer, cx);
            diff.set_secondary_diff(unstaged_diff, cx);
            diff
        });

        // Edit the buffer in the region between the unstaged hunk end (offset 8)
        // and the primary hunk end (offset 12). This shifts the primary hunk end
        // but not the unstaged hunk end.
        buffer.edit([(9..9, "Z")]);

        uncommitted_diff.update(cx, |diff, cx| {
            diff.stage_or_unstage_all_hunks(true, &buffer, true, cx);
        });
    }

    #[gpui::test]
    async fn test_toggling_stage_and_unstage_same_hunk(cx: &mut TestAppContext) {
        let head_text = "
            one
            two
            three
        "
        .unindent();
        let index_text = head_text.clone();
        let buffer_text = "
            one
            three
        "
        .unindent();

        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            buffer_text.clone(),
        );
        let unstaged_diff = cx.new(|cx| BufferDiff::new_with_base_text(&index_text, &buffer, cx));
        let uncommitted_diff = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(&head_text, &buffer, cx);
            diff.set_secondary_diff(unstaged_diff.clone(), cx);
            diff
        });

        uncommitted_diff.update(cx, |diff, cx| {
            let hunk = diff.snapshot(cx).hunks(&buffer).next().unwrap();

            let new_index_text = diff
                .stage_or_unstage_hunks(true, std::slice::from_ref(&hunk), &buffer, true, cx)
                .unwrap()
                .to_string();
            assert_eq!(new_index_text, buffer_text);

            let hunk = diff.snapshot(cx).hunks(&buffer).next().unwrap();
            assert_eq!(
                hunk.secondary_status,
                DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
            );

            let index_text = diff
                .stage_or_unstage_hunks(false, &[hunk], &buffer, true, cx)
                .unwrap()
                .to_string();
            assert_eq!(index_text, head_text);

            let hunk = diff.snapshot(cx).hunks(&buffer).next().unwrap();
            // optimistically unstaged (fine, could also be HasSecondaryHunk)
            assert_eq!(
                hunk.secondary_status,
                DiffHunkSecondaryStatus::SecondaryHunkAdditionPending
            );
        });
    }

    #[gpui::test]
    async fn test_set_pending_hunks_change_covers_replaced_hunks(cx: &mut TestAppContext) {
        let base_text = "
            zero
            one
            two
            three
            four
            five
        "
        .unindent();
        let buffer_text = "
            ZERO
            one
            two
            THREE
            four
            FIVE
        "
        .unindent();
        let buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1).unwrap(), buffer_text);
        let diff = cx.new(|cx| BufferDiff::new_with_base_text(&base_text, &buffer, cx));

        // Install a whole-file pending hunk, as the no-HEAD staging paths do.
        let version = buffer.version();
        diff.update(cx, |diff, cx| {
            diff.set_pending_hunks(
                &[PendingHunk::new(
                    Anchor::min_max_range_for_buffer(buffer.remote_id()),
                    0..base_text.len(),
                    version.clone(),
                    PendingSense::SetSecondaryStatus { stage: true },
                )],
                &buffer,
                cx,
            )
        });

        let (tx, rx) = mpsc::channel();
        let subscription =
            cx.update(|cx| cx.subscribe(&diff, move |_, event, _| tx.send(event.clone()).unwrap()));

        // Replace it with a narrower hunk; the emitted change must still cover
        // the whole extent of the replaced hunk.
        diff.update(cx, |diff, cx| {
            diff.set_pending_hunks(
                &[PendingHunk::new(
                    buffer.anchor_before(Point::new(3, 0))..buffer.anchor_before(Point::new(4, 0)),
                    base_text.find("three").unwrap()..base_text.find("four").unwrap(),
                    version,
                    PendingSense::Suppress,
                )],
                &buffer,
                cx,
            )
        });

        drop(subscription);
        let events = rx.into_iter().collect::<Vec<_>>();
        match events.as_slice() {
            [
                BufferDiffEvent::DiffChanged(DiffChanged {
                    changed_range: Some(changed_range),
                    ..
                }),
            ] => {
                assert_eq!(
                    changed_range.to_point(&buffer),
                    Point::zero()..buffer.max_point(),
                );
            }
            _ => panic!("unexpected events: {:?}", events),
        }
    }

    #[gpui::test]
    async fn test_buffer_diff_compare(cx: &mut TestAppContext) {
        let base_text = "
            zero
            one
            two
            three
            four
            five
            six
            seven
            eight
            nine
        "
        .unindent();

        let buffer_text_1 = "
            one
            three
            four
            five
            SIX
            seven
            eight
            NINE
        "
        .unindent();

        let mut buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1).unwrap(), buffer_text_1);

        let empty_diff = cx.update(|cx| BufferDiff::new(&buffer, None, None, cx).snapshot(cx));
        let diff_1 = BufferDiffSnapshot::new_sync(&buffer, base_text.clone(), cx);
        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &diff_1.hunks,
            &empty_diff.hunks,
            &buffer,
            &buffer,
            &diff_1.base_text(),
            &diff_1.base_text(),
        );
        let range = changed_range.unwrap();
        assert_eq!(range.to_point(&buffer), Point::new(0, 0)..Point::new(8, 0));
        let base_text_range = base_text_changed_range.unwrap();
        assert_eq!(
            base_text_range.to_point(diff_1.base_text()),
            Point::new(0, 0)..Point::new(10, 0)
        );

        // Edit does affects the diff because it recalculates word diffs.
        buffer.edit_via_marked_text(
            &"
                one
                three
                four
                five
                «SIX.5»
                seven
                eight
                NINE
            "
            .unindent(),
        );
        let diff_2 = BufferDiffSnapshot::new_sync(&buffer, base_text.clone(), cx);
        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &diff_2.hunks,
            &diff_1.hunks,
            &buffer,
            &buffer,
            diff_2.base_text(),
            diff_2.base_text(),
        );
        assert_eq!(
            changed_range.unwrap().to_point(&buffer),
            Point::new(4, 0)..Point::new(5, 0),
        );
        assert_eq!(
            base_text_changed_range
                .unwrap()
                .to_point(diff_2.base_text()),
            Point::new(6, 0)..Point::new(7, 0),
        );

        // Edit turns a deletion hunk into a modification.
        buffer.edit_via_marked_text(
            &"
                one
                «THREE»
                four
                five
                SIX.5
                seven
                eight
                NINE
            "
            .unindent(),
        );
        let diff_3 = BufferDiffSnapshot::new_sync(&buffer, base_text.clone(), cx);
        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &diff_3.hunks,
            &diff_2.hunks,
            &buffer,
            &buffer,
            diff_3.base_text(),
            diff_3.base_text(),
        );
        let range = changed_range.unwrap();
        assert_eq!(range.to_point(&buffer), Point::new(1, 0)..Point::new(2, 0));
        let base_text_range = base_text_changed_range.unwrap();
        assert_eq!(
            base_text_range.to_point(diff_3.base_text()),
            Point::new(2, 0)..Point::new(4, 0)
        );

        // Edit turns a modification hunk into a deletion.
        buffer.edit_via_marked_text(
            &"
                one
                THREE
                four
                five«»
                seven
                eight
                NINE
            "
            .unindent(),
        );
        let diff_4 = BufferDiffSnapshot::new_sync(&buffer, base_text.clone(), cx);
        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &diff_4.hunks,
            &diff_3.hunks,
            &buffer,
            &buffer,
            diff_4.base_text(),
            diff_4.base_text(),
        );
        let range = changed_range.unwrap();
        assert_eq!(range.to_point(&buffer), Point::new(3, 4)..Point::new(4, 0));
        let base_text_range = base_text_changed_range.unwrap();
        assert_eq!(
            base_text_range.to_point(diff_4.base_text()),
            Point::new(6, 0)..Point::new(7, 0)
        );

        // Edit introduces a new insertion hunk.
        buffer.edit_via_marked_text(
            &"
                one
                THREE
                four«
                FOUR.5
                »five
                seven
                eight
                NINE
            "
            .unindent(),
        );
        let diff_5 = BufferDiffSnapshot::new_sync(buffer.snapshot(), base_text.clone(), cx);
        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &diff_5.hunks,
            &diff_4.hunks,
            &buffer,
            &buffer,
            diff_5.base_text(),
            diff_5.base_text(),
        );
        let range = changed_range.unwrap();
        assert_eq!(range.to_point(&buffer), Point::new(3, 0)..Point::new(4, 0));
        let base_text_range = base_text_changed_range.unwrap();
        assert_eq!(
            base_text_range.to_point(diff_5.base_text()),
            Point::new(5, 0)..Point::new(5, 0)
        );

        // Edit removes a hunk.
        buffer.edit_via_marked_text(
            &"
                one
                THREE
                four
                FOUR.5
                five
                seven
                eight
                «nine»
            "
            .unindent(),
        );
        let diff_6 = BufferDiffSnapshot::new_sync(buffer.snapshot(), base_text.clone(), cx);
        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &diff_6.hunks,
            &diff_5.hunks,
            &buffer,
            &buffer,
            diff_6.base_text(),
            diff_6.base_text(),
        );
        let range = changed_range.unwrap();
        assert_eq!(range.to_point(&buffer), Point::new(7, 0)..Point::new(8, 0));
        let base_text_range = base_text_changed_range.unwrap();
        assert_eq!(
            base_text_range.to_point(diff_6.base_text()),
            Point::new(9, 0)..Point::new(10, 0)
        );

        buffer.edit_via_marked_text(
            &"
                one
                THREE
                four«»
                five
                seven
                eight
                «NINE»
            "
            .unindent(),
        );

        let diff_7 = BufferDiffSnapshot::new_sync(buffer.snapshot(), base_text.clone(), cx);
        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &diff_7.hunks,
            &diff_6.hunks,
            &buffer,
            &buffer,
            diff_7.base_text(),
            diff_7.base_text(),
        );
        let range = changed_range.unwrap();
        assert_eq!(range.to_point(&buffer), Point::new(2, 4)..Point::new(7, 0));
        let base_text_range = base_text_changed_range.unwrap();
        assert_eq!(
            base_text_range.to_point(diff_7.base_text()),
            Point::new(5, 0)..Point::new(10, 0)
        );

        buffer.edit_via_marked_text(
            &"
                one
                THREE
                four
                five«»seven
                eight
                NINE
            "
            .unindent(),
        );

        let diff_8 = BufferDiffSnapshot::new_sync(buffer.snapshot(), base_text, cx);
        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &diff_8.hunks,
            &diff_7.hunks,
            &buffer,
            &buffer,
            diff_8.base_text(),
            diff_8.base_text(),
        );
        let range = changed_range.unwrap();
        assert_eq!(range.to_point(&buffer), Point::new(3, 0)..Point::new(3, 4));
        let base_text_range = base_text_changed_range.unwrap();
        assert_eq!(
            base_text_range.to_point(diff_8.base_text()),
            Point::new(5, 0)..Point::new(8, 0)
        );
    }

    #[gpui::test(iterations = 100)]
    async fn test_staging_and_unstaging_hunks(cx: &mut TestAppContext, mut rng: StdRng) {
        fn gen_line(rng: &mut StdRng) -> String {
            if rng.random_bool(0.2) {
                "\n".to_owned()
            } else {
                let c = rng.random_range('A'..='Z');
                format!("{c}{c}{c}\n")
            }
        }

        fn gen_working_copy(rng: &mut StdRng, head: &str) -> String {
            let mut old_lines = {
                let mut old_lines = Vec::new();
                let old_lines_iter = head.lines();
                for line in old_lines_iter {
                    assert!(!line.ends_with("\n"));
                    old_lines.push(line.to_owned());
                }
                if old_lines.last().is_some_and(|line| line.is_empty()) {
                    old_lines.pop();
                }
                old_lines.into_iter()
            };
            let mut result = String::new();
            let unchanged_count = rng.random_range(0..=old_lines.len());
            result +=
                &old_lines
                    .by_ref()
                    .take(unchanged_count)
                    .fold(String::new(), |mut s, line| {
                        writeln!(&mut s, "{line}").unwrap();
                        s
                    });
            while old_lines.len() > 0 {
                let deleted_count = rng.random_range(0..=old_lines.len());
                let _advance = old_lines
                    .by_ref()
                    .take(deleted_count)
                    .map(|line| line.len() + 1)
                    .sum::<usize>();
                let minimum_added = if deleted_count == 0 { 1 } else { 0 };
                let added_count = rng.random_range(minimum_added..=5);
                let addition = (0..added_count).map(|_| gen_line(rng)).collect::<String>();
                result += &addition;

                if old_lines.len() > 0 {
                    let blank_lines = old_lines.clone().take_while(|line| line.is_empty()).count();
                    if blank_lines == old_lines.len() {
                        break;
                    };
                    let unchanged_count =
                        rng.random_range((blank_lines + 1).max(1)..=old_lines.len());
                    result += &old_lines.by_ref().take(unchanged_count).fold(
                        String::new(),
                        |mut s, line| {
                            writeln!(&mut s, "{line}").unwrap();
                            s
                        },
                    );
                }
            }
            result
        }

        fn uncommitted_diff(
            working_copy: &language::BufferSnapshot,
            index_text: &Rope,
            head_text: String,
            cx: &mut TestAppContext,
        ) -> Entity<BufferDiff> {
            let secondary = cx.new(|cx| {
                BufferDiff::new_with_base_text(&index_text.to_string(), &working_copy.text, cx)
            });
            cx.new(|cx| {
                let mut diff = BufferDiff::new_with_base_text(&head_text, &working_copy.text, cx);
                diff.secondary_diff = Some(secondary);
                diff
            })
        }

        let operations = std::env::var("OPERATIONS")
            .map(|i| i.parse().expect("invalid `OPERATIONS` variable"))
            .unwrap_or(10);

        let rng = &mut rng;
        let head_text = ('a'..='z').fold(String::new(), |mut s, c| {
            writeln!(&mut s, "{c}{c}{c}").unwrap();
            s
        });
        let working_copy = gen_working_copy(rng, &head_text);
        let working_copy = cx.new(|cx| {
            language::Buffer::local_normalized(
                Rope::from(working_copy.as_str()),
                text::LineEnding::default(),
                cx,
            )
        });
        let working_copy = working_copy.read_with(cx, |working_copy, _| working_copy.snapshot());
        let mut index_text = if rng.random() {
            Rope::from(head_text.as_str())
        } else {
            working_copy.as_rope().clone()
        };

        let mut diff = uncommitted_diff(&working_copy, &index_text, head_text.clone(), cx);
        let mut hunks = diff.update(cx, |diff, cx| {
            diff.snapshot(cx)
                .hunks_intersecting_range(
                    Anchor::min_max_range_for_buffer(diff.buffer_id),
                    &working_copy,
                )
                .collect::<Vec<_>>()
        });
        if hunks.is_empty() {
            return;
        }

        for _ in 0..operations {
            let i = rng.random_range(0..hunks.len());
            let hunk = &mut hunks[i];
            let hunk_to_change = hunk.clone();
            let stage = match hunk.secondary_status {
                DiffHunkSecondaryStatus::HasSecondaryHunk => {
                    hunk.secondary_status = DiffHunkSecondaryStatus::NoSecondaryHunk;
                    true
                }
                DiffHunkSecondaryStatus::NoSecondaryHunk => {
                    hunk.secondary_status = DiffHunkSecondaryStatus::HasSecondaryHunk;
                    false
                }
                _ => unreachable!(),
            };

            index_text = diff.update(cx, |diff, cx| {
                diff.stage_or_unstage_hunks(stage, &[hunk_to_change], &working_copy, true, cx)
                    .unwrap()
            });

            diff = uncommitted_diff(&working_copy, &index_text, head_text.clone(), cx);
            let found_hunks = diff.update(cx, |diff, cx| {
                diff.snapshot(cx)
                    .hunks_intersecting_range(
                        Anchor::min_max_range_for_buffer(diff.buffer_id),
                        &working_copy,
                    )
                    .collect::<Vec<_>>()
            });
            assert_eq!(hunks.len(), found_hunks.len());

            for (expected_hunk, found_hunk) in hunks.iter().zip(&found_hunks) {
                assert_eq!(
                    expected_hunk.buffer_range.to_point(&working_copy),
                    found_hunk.buffer_range.to_point(&working_copy)
                );
                assert_eq!(
                    expected_hunk.diff_base_byte_range,
                    found_hunk.diff_base_byte_range
                );
                assert_eq!(expected_hunk.secondary_status, found_hunk.secondary_status);
            }
            hunks = found_hunks;
        }
    }

    #[gpui::test]
    async fn test_changed_ranges(cx: &mut gpui::TestAppContext) {
        let base_text = "
            one
            two
            three
            four
            five
            six
        "
        .unindent();
        let buffer_text = "
            one
            TWO
            three
            four
            FIVE
            six
        "
        .unindent();
        let buffer = cx.new(|cx| language::Buffer::local(buffer_text, cx));
        let diff = cx.new(|cx| {
            BufferDiff::new_with_base_text(&base_text, &buffer.read(cx).text_snapshot(), cx)
        });
        cx.run_until_parked();
        let (tx, rx) = mpsc::channel();
        let subscription =
            cx.update(|cx| cx.subscribe(&diff, move |_, event, _| tx.send(event.clone()).unwrap()));

        let snapshot = buffer.update(cx, |buffer, cx| {
            buffer.set_text(
                "
                ONE
                TWO
                THREE
                FOUR
                FIVE
                SIX
            "
                .unindent(),
                cx,
            );
            buffer.text_snapshot()
        });
        let base_text_snapshot = diff.read_with(cx, |diff, cx| diff.base_text(cx));
        let update = diff
            .update(cx, |diff, cx| {
                diff.update_diff(
                    snapshot.clone(),
                    &base_text_snapshot,
                    Some(Arc::from(base_text_snapshot.text())),
                    cx,
                )
            })
            .await;
        diff.update(cx, |diff, cx| diff.set_snapshot(update, cx));
        cx.run_until_parked();
        drop(subscription);
        let events = rx.into_iter().collect::<Vec<_>>();
        match events.as_slice() {
            [
                BufferDiffEvent::DiffChanged(DiffChanged {
                    changed_range: _,
                    base_text_changed_range,
                    extended_range: _,
                    base_text_changed: _,
                }),
            ] => {
                // TODO(cole) this seems like it should pass but currently fails (see compare_hunks)
                // assert_eq!(
                //     *changed_range,
                //     Some(Anchor::min_max_range_for_buffer(
                //         buffer.read_with(cx, |buffer, _| buffer.remote_id())
                //     ))
                // );
                assert_eq!(*base_text_changed_range, Some(0..base_text.len()));
            }
            _ => panic!("unexpected events: {:?}", events),
        }
    }

    #[gpui::test]
    async fn test_extended_range(cx: &mut TestAppContext) {
        let base_text = "
            aaa
            bbb





            ccc
            ddd
        "
        .unindent();

        let buffer_text = "
            aaa
            bbb





            CCC
            ddd
        "
        .unindent();

        let mut buffer = Buffer::new(ReplicaId::LOCAL, BufferId::new(1).unwrap(), buffer_text);
        let old_buffer = buffer.snapshot().clone();
        let diff_a = BufferDiffSnapshot::new_sync(&buffer, base_text.clone(), cx);

        buffer.edit([(Point::new(1, 3)..Point::new(1, 3), "\n")]);
        let diff_b = BufferDiffSnapshot::new_sync(&buffer, base_text, cx);

        let DiffChanged {
            changed_range,
            base_text_changed_range: _,
            extended_range,
            base_text_changed: _,
        } = compare_hunks(
            &diff_b.hunks,
            &diff_a.hunks,
            &old_buffer,
            &buffer,
            &diff_a.base_text(),
            &diff_a.base_text(),
        );

        let changed_range = changed_range.unwrap();
        assert_eq!(
            changed_range.to_point(&buffer),
            Point::new(7, 0)..Point::new(9, 0),
            "changed_range should span from old hunk position to new hunk end"
        );

        let extended_range = extended_range.unwrap();
        assert_eq!(
            extended_range.start.to_point(&buffer),
            Point::new(1, 3),
            "extended_range.start should extend to include the edit outside changed_range"
        );
        assert_eq!(
            extended_range.end.to_point(&buffer),
            Point::new(9, 0),
            "extended_range.end should collapse to changed_range.end when no edits in end margin"
        );

        let base_text_2 = "
            one
            two
            three
            four
            five
            six
            seven
            eight
        "
        .unindent();

        let buffer_text_2 = "
            ONE
            two
            THREE
            four
            FIVE
            six
            SEVEN
            eight
        "
        .unindent();

        let mut buffer_2 = Buffer::new(ReplicaId::LOCAL, BufferId::new(2).unwrap(), buffer_text_2);
        let old_buffer_2 = buffer_2.snapshot().clone();
        let diff_2a = BufferDiffSnapshot::new_sync(&buffer_2, base_text_2.clone(), cx);

        buffer_2.edit([(Point::new(4, 0)..Point::new(4, 4), "FIVE_CHANGED")]);
        let diff_2b = BufferDiffSnapshot::new_sync(&buffer_2, base_text_2, cx);

        let DiffChanged {
            changed_range,
            base_text_changed_range: _,
            extended_range,
            base_text_changed: _,
        } = compare_hunks(
            &diff_2b.hunks,
            &diff_2a.hunks,
            &old_buffer_2,
            &buffer_2,
            &diff_2a.base_text(),
            &diff_2a.base_text(),
        );

        let changed_range = changed_range.unwrap();
        assert_eq!(
            changed_range.to_point(&buffer_2),
            Point::new(4, 0)..Point::new(5, 0),
            "changed_range should be just the hunk that changed (FIVE)"
        );

        let extended_range = extended_range.unwrap();
        assert_eq!(
            extended_range.to_point(&buffer_2),
            Point::new(4, 0)..Point::new(5, 0),
            "extended_range should equal changed_range when edit is within the hunk"
        );
    }

    #[gpui::test]
    async fn test_buffer_diff_compare_with_base_text_change(_cx: &mut TestAppContext) {
        // Use a shared base text buffer so that anchors from old and new snapshots
        // share the same remote_id and resolve correctly across versions.
        let initial_base = "aaa\nbbb\nccc\nddd\neee\n";
        let mut base_text_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(99).unwrap(),
            initial_base.to_string(),
        );

        // --- Scenario 1: Base text gains a line, producing a new deletion hunk ---
        //
        // Buffer has a modification (ccc → CCC). When the base text gains
        // a new line "XXX" after "aaa", the diff now also contains a
        // deletion for that line, and the modification hunk shifts in the
        // base text.
        let buffer_text_1 = "aaa\nbbb\nCCC\nddd\neee\n";
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            buffer_text_1.to_string(),
        );

        let old_base_snapshot_1 = base_text_buffer.snapshot().clone();
        let old_hunks_1 = compute_hunks(
            Some((Arc::from(initial_base), Rope::from(initial_base))),
            buffer.snapshot(),
            None,
        );

        // Insert "XXX\n" after "aaa\n" in the base text.
        base_text_buffer.edit([(4..4, "XXX\n")]);
        let new_base_str_1: Arc<str> = Arc::from(base_text_buffer.text().as_str());
        let new_base_snapshot_1 = base_text_buffer.snapshot();

        let new_hunks_1 = compute_hunks(
            Some((new_base_str_1.clone(), Rope::from(new_base_str_1.as_ref()))),
            buffer.snapshot(),
            None,
        );

        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &new_hunks_1,
            &old_hunks_1,
            &buffer.snapshot(),
            &buffer.snapshot(),
            &old_base_snapshot_1,
            &new_base_snapshot_1,
        );

        // The new deletion hunk (XXX) starts at buffer row 1 and the
        // modification hunk (ccc → CCC) now has a different
        // diff_base_byte_range, so the changed range spans both.
        let range = changed_range.unwrap();
        assert_eq!(range.to_point(&buffer), Point::new(1, 0)..Point::new(3, 0),);
        let base_range = base_text_changed_range.unwrap();
        assert_eq!(
            base_range.to_point(&new_base_snapshot_1),
            Point::new(1, 0)..Point::new(4, 0),
        );

        // --- Scenario 2: Base text changes to match the buffer (hunk disappears) ---
        //
        // Start fresh with a simple base text.
        let simple_base = "one\ntwo\nthree\n";
        let mut base_buf_2 = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(100).unwrap(),
            simple_base.to_string(),
        );

        let buffer_text_2 = "one\nTWO\nthree\n";
        let buffer_2 = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(2).unwrap(),
            buffer_text_2.to_string(),
        );

        let old_base_snapshot_2 = base_buf_2.snapshot().clone();
        let old_hunks_2 = compute_hunks(
            Some((Arc::from(simple_base), Rope::from(simple_base))),
            buffer_2.snapshot(),
            None,
        );

        // The base text is edited so "two" becomes "TWO", now matching the buffer.
        base_buf_2.edit([(4..7, "TWO")]);
        let new_base_str_2: Arc<str> = Arc::from(base_buf_2.text().as_str());
        let new_base_snapshot_2 = base_buf_2.snapshot();

        let new_hunks_2 = compute_hunks(
            Some((new_base_str_2.clone(), Rope::from(new_base_str_2.as_ref()))),
            buffer_2.snapshot(),
            None,
        );

        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &new_hunks_2,
            &old_hunks_2,
            &buffer_2.snapshot(),
            &buffer_2.snapshot(),
            &old_base_snapshot_2,
            &new_base_snapshot_2,
        );

        // The old modification hunk (two → TWO) is now gone because the
        // base text matches the buffer. The changed range covers where the
        // old hunk used to be.
        let range = changed_range.unwrap();
        assert_eq!(
            range.to_point(&buffer_2),
            Point::new(1, 0)..Point::new(2, 0),
        );
        let base_range = base_text_changed_range.unwrap();
        // The old hunk's diff_base_byte_range covered "two\n" (bytes 4..8).
        // anchor_after(4) is right-biased at the start of the deleted "two",
        // so after the edit replacing "two" with "TWO" it resolves past the
        // insertion to Point(1, 3).
        assert_eq!(
            base_range.to_point(&new_base_snapshot_2),
            Point::new(1, 3)..Point::new(2, 0),
        );

        // --- Scenario 3: Base text edit changes one hunk but not another ---
        //
        // Two modification hunks exist. Only one of them is resolved by
        // the base text change; the other remains identical.
        let base_3 = "aaa\nbbb\nccc\nddd\neee\n";
        let mut base_buf_3 = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(101).unwrap(),
            base_3.to_string(),
        );

        let buffer_text_3 = "aaa\nBBB\nccc\nDDD\neee\n";
        let buffer_3 = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(3).unwrap(),
            buffer_text_3.to_string(),
        );

        let old_base_snapshot_3 = base_buf_3.snapshot().clone();
        let old_hunks_3 = compute_hunks(
            Some((Arc::from(base_3), Rope::from(base_3))),
            buffer_3.snapshot(),
            None,
        );

        // Change "ddd" to "DDD" in the base text so that hunk disappears,
        // but "bbb" stays, so its hunk remains.
        base_buf_3.edit([(12..15, "DDD")]);
        let new_base_str_3: Arc<str> = Arc::from(base_buf_3.text().as_str());
        let new_base_snapshot_3 = base_buf_3.snapshot();

        let new_hunks_3 = compute_hunks(
            Some((new_base_str_3.clone(), Rope::from(new_base_str_3.as_ref()))),
            buffer_3.snapshot(),
            None,
        );

        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &new_hunks_3,
            &old_hunks_3,
            &buffer_3.snapshot(),
            &buffer_3.snapshot(),
            &old_base_snapshot_3,
            &new_base_snapshot_3,
        );

        // Only the second hunk (ddd → DDD) disappeared; the first hunk
        // (bbb → BBB) is unchanged, so the changed range covers only line 3.
        let range = changed_range.unwrap();
        assert_eq!(
            range.to_point(&buffer_3),
            Point::new(3, 0)..Point::new(4, 0),
        );
        let base_range = base_text_changed_range.unwrap();
        // anchor_after(12) is right-biased at the start of deleted "ddd",
        // so after the edit replacing "ddd" with "DDD" it resolves past
        // the insertion to Point(3, 3).
        assert_eq!(
            base_range.to_point(&new_base_snapshot_3),
            Point::new(3, 3)..Point::new(4, 0),
        );

        // --- Scenario 4: Both buffer and base text change simultaneously ---
        //
        // The buffer gains an edit that introduces a new hunk while the
        // base text also changes.
        let base_4 = "alpha\nbeta\ngamma\ndelta\n";
        let mut base_buf_4 = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(102).unwrap(),
            base_4.to_string(),
        );

        let buffer_text_4 = "alpha\nBETA\ngamma\ndelta\n";
        let mut buffer_4 = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(4).unwrap(),
            buffer_text_4.to_string(),
        );

        let old_base_snapshot_4 = base_buf_4.snapshot().clone();
        let old_buffer_snapshot_4 = buffer_4.snapshot().clone();
        let old_hunks_4 = compute_hunks(
            Some((Arc::from(base_4), Rope::from(base_4))),
            buffer_4.snapshot(),
            None,
        );

        // Edit the buffer: change "delta" to "DELTA" (new modification hunk).
        buffer_4.edit_via_marked_text(
            &"
                alpha
                BETA
                gamma
                «DELTA»
            "
            .unindent(),
        );

        // Edit the base text: change "beta" to "BETA" (resolves that hunk).
        base_buf_4.edit([(6..10, "BETA")]);
        let new_base_str_4: Arc<str> = Arc::from(base_buf_4.text().as_str());
        let new_base_snapshot_4 = base_buf_4.snapshot();

        let new_hunks_4 = compute_hunks(
            Some((new_base_str_4.clone(), Rope::from(new_base_str_4.as_ref()))),
            buffer_4.snapshot(),
            None,
        );

        let DiffChanged {
            changed_range,
            base_text_changed_range,
            extended_range: _,
            base_text_changed: _,
        } = compare_hunks(
            &new_hunks_4,
            &old_hunks_4,
            &old_buffer_snapshot_4,
            &buffer_4.snapshot(),
            &old_base_snapshot_4,
            &new_base_snapshot_4,
        );

        // The old BETA hunk (line 1) is gone and a new DELTA hunk (line 3)
        // appeared, so the changed range spans from line 1 through line 4.
        let range = changed_range.unwrap();
        assert_eq!(
            range.to_point(&buffer_4),
            Point::new(1, 0)..Point::new(4, 0),
        );
        let base_range = base_text_changed_range.unwrap();
        // The old BETA hunk's base range started at byte 6 ("beta"). After
        // the base text edit replacing "beta" with "BETA", anchor_after(6)
        // resolves past the insertion to Point(1, 4).
        assert_eq!(
            base_range.to_point(&new_base_snapshot_4),
            Point::new(1, 4)..Point::new(4, 0),
        );
    }

    #[gpui::test(iterations = 100)]
    async fn test_patch_for_range_random(cx: &mut TestAppContext, mut rng: StdRng) {
        fn gen_line(rng: &mut StdRng) -> String {
            if rng.random_bool(0.2) {
                "\n".to_owned()
            } else {
                let c = rng.random_range('A'..='Z');
                format!("{c}{c}{c}\n")
            }
        }

        fn gen_text(rng: &mut StdRng, line_count: usize) -> String {
            (0..line_count).map(|_| gen_line(rng)).collect()
        }

        fn gen_edits_from(rng: &mut StdRng, base: &str) -> String {
            let mut old_lines: Vec<&str> = base.lines().collect();
            let mut result = String::new();

            while !old_lines.is_empty() {
                let unchanged_count = rng.random_range(0..=old_lines.len());
                for _ in 0..unchanged_count {
                    if old_lines.is_empty() {
                        break;
                    }
                    result.push_str(old_lines.remove(0));
                    result.push('\n');
                }

                if old_lines.is_empty() {
                    break;
                }

                let deleted_count = rng.random_range(0..=old_lines.len().min(3));
                for _ in 0..deleted_count {
                    if old_lines.is_empty() {
                        break;
                    }
                    old_lines.remove(0);
                }

                let minimum_added = if deleted_count == 0 { 1 } else { 0 };
                let added_count = rng.random_range(minimum_added..=3);
                for _ in 0..added_count {
                    result.push_str(&gen_line(rng));
                }
            }

            result
        }

        fn random_point_in_text(rng: &mut StdRng, lines: &[&str]) -> Point {
            if lines.is_empty() {
                return Point::zero();
            }
            let row = rng.random_range(0..lines.len() as u32);
            let line = lines[row as usize];
            let col = if line.is_empty() {
                0
            } else {
                rng.random_range(0..=line.len() as u32)
            };
            Point::new(row, col)
        }

        fn random_range_in_text(rng: &mut StdRng, lines: &[&str]) -> RangeInclusive<Point> {
            let start = random_point_in_text(rng, lines);
            let end = random_point_in_text(rng, lines);
            if start <= end {
                start..=end
            } else {
                end..=start
            }
        }

        fn points_in_range(range: &RangeInclusive<Point>, lines: &[&str]) -> Vec<Point> {
            let mut points = Vec::new();
            for row in range.start().row..=range.end().row {
                if row as usize >= lines.len() {
                    points.push(Point::new(row, 0));
                    continue;
                }
                let line = lines[row as usize];
                let start_col = if row == range.start().row {
                    range.start().column
                } else {
                    0
                };
                let end_col = if row == range.end().row {
                    range.end().column
                } else {
                    line.len() as u32
                };
                for col in start_col..=end_col {
                    points.push(Point::new(row, col));
                }
            }
            points
        }

        let rng = &mut rng;

        let line_count = rng.random_range(5..20);
        let base_text = gen_text(rng, line_count);
        let initial_buffer_text = gen_edits_from(rng, &base_text);

        let mut buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            initial_buffer_text.clone(),
        );

        let diff = BufferDiffSnapshot::new_sync(&buffer, base_text.clone(), cx);

        let edit_count = rng.random_range(1..=5);
        for _ in 0..edit_count {
            let buffer_text = buffer.text();
            if buffer_text.is_empty() {
                buffer.edit([(0..0, gen_line(rng))]);
            } else {
                let lines: Vec<&str> = buffer_text.lines().collect();
                let start_row = rng.random_range(0..lines.len());
                let end_row = rng.random_range(start_row..=lines.len().min(start_row + 3));

                let start_col = if start_row < lines.len() {
                    rng.random_range(0..=lines[start_row].len())
                } else {
                    0
                };
                let end_col = if end_row < lines.len() {
                    rng.random_range(0..=lines[end_row].len())
                } else {
                    0
                };

                let start_offset = buffer
                    .point_to_offset(Point::new(start_row as u32, start_col as u32))
                    .min(buffer.len());
                let end_offset = buffer
                    .point_to_offset(Point::new(end_row as u32, end_col as u32))
                    .min(buffer.len());

                let (start, end) = if start_offset <= end_offset {
                    (start_offset, end_offset)
                } else {
                    (end_offset, start_offset)
                };

                let new_text = if rng.random_bool(0.3) {
                    String::new()
                } else {
                    let line_count = rng.random_range(0..=2);
                    gen_text(rng, line_count)
                };

                buffer.edit([(start..end, new_text)]);
            }
        }

        let buffer_snapshot = buffer.snapshot();

        let buffer_text = buffer_snapshot.text();
        let buffer_lines: Vec<&str> = buffer_text.lines().collect();
        let base_lines: Vec<&str> = base_text.lines().collect();

        let test_count = 10;
        for _ in 0..test_count {
            let range = random_range_in_text(rng, &buffer_lines);
            let points = points_in_range(&range, &buffer_lines);

            let optimized_patch = diff
                .view(WhitespaceDiffFilter::FollowSettings)
                .patch_for_buffer_range(range.clone(), &buffer_snapshot);
            let naive_patch = diff.patch_for_buffer_range_naive(&buffer_snapshot);

            for point in points {
                let optimized_edit = optimized_patch.edit_for_old_position(point);
                let naive_edit = naive_patch.edit_for_old_position(point);

                assert_eq!(
                    optimized_edit,
                    naive_edit,
                    "patch_for_buffer_range mismatch at point {:?} in range {:?}\nbase_text: {:?}\ninitial_buffer: {:?}\ncurrent_buffer: {:?}",
                    point,
                    range,
                    base_text,
                    initial_buffer_text,
                    buffer_snapshot.text()
                );
            }
        }

        for _ in 0..test_count {
            let range = random_range_in_text(rng, &base_lines);
            let points = points_in_range(&range, &base_lines);

            let optimized_patch = diff
                .view(WhitespaceDiffFilter::FollowSettings)
                .patch_for_base_text_range(range.clone(), &buffer_snapshot);
            let naive_patch = diff.patch_for_base_text_range_naive(&buffer_snapshot);

            for point in points {
                let optimized_edit = optimized_patch.edit_for_old_position(point);
                let naive_edit = naive_patch.edit_for_old_position(point);

                assert_eq!(
                    optimized_edit,
                    naive_edit,
                    "patch_for_base_text_range mismatch at point {:?} in range {:?}\nbase_text: {:?}\ninitial_buffer: {:?}\ncurrent_buffer: {:?}",
                    point,
                    range,
                    base_text,
                    initial_buffer_text,
                    buffer_snapshot.text()
                );
            }
        }
    }

    #[gpui::test]
    async fn test_set_base_text_with_crlf(cx: &mut gpui::TestAppContext) {
        let base_text_crlf = "one\r\ntwo\r\nthree\r\nfour\r\nfive\r\n";
        let base_text_lf = "one\ntwo\nthree\nfour\nfive\n";
        assert_ne!(base_text_crlf.len(), base_text_lf.len());

        let buffer_text = "one\nTWO\nthree\nfour\nfive\n";
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            buffer_text.to_string(),
        );
        let buffer_snapshot = buffer.snapshot();

        let diff = cx.new(|cx| BufferDiff::new(&buffer_snapshot, None, None, cx));
        diff.update(cx, |diff, cx| {
            diff.set_base_text(Some(Arc::from(base_text_crlf)), buffer_snapshot.clone(), cx)
        })
        .await;
        cx.run_until_parked();

        let snapshot = diff.update(cx, |diff, cx| diff.snapshot(cx));
        snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .buffer_point_to_base_text_range(Point::new(0, 0), &buffer_snapshot);
        snapshot
            .view(WhitespaceDiffFilter::FollowSettings)
            .buffer_point_to_base_text_range(Point::new(1, 0), &buffer_snapshot);
    }
}
