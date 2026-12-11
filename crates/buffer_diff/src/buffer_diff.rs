mod whitespace;
#[cfg(test)]
mod whitespace_tests;

pub use whitespace::WhitespaceDiffFilter;

use gpui::{
    AnyWeakEntity, App, AppContext as _, Context, Entity, EntityId, EventEmitter, Subscription,
    Task,
};
use imara_diff::{Algorithm, Diff, InternedInput, sources::lines};
pub use language::language_settings::WhitespaceDiffMode;
use language::{
    Capability, DiffOptions, Language, LanguageName, LanguageRegistry,
    language_settings::LanguageSettings, word_diff_ranges,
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
use text::{
    Anchor, Bias, BufferId, Edit, OffsetRangeExt, Patch, Point, ToOffset as _, ToPoint as _,
};
use util::{ResultExt, debug_panic};
use whitespace::{
    WhitespaceModeDiff, base_text_range_for_buffer_range_whitespace,
    compute_whitespace_and_alignment_hunks, prev_alignment_hunk_can_trim,
    push_disjoint_alignment_edit, push_whitespace_uncommitted_index_edits, ranges_overlap,
    separate_touching_edits,
};

pub const MAX_WORD_DIFF_LINE_COUNT: usize = 5;

pub struct BufferDiff {
    pub buffer_id: BufferId,
    base_text_buffer: Entity<language::Buffer>,
    file: Option<Arc<dyn language::File>>,
    diff_snapshot: Option<BufferDiffSnapshot>,
    secondary_diff: Option<Entity<BufferDiff>>,
    buffer_snapshot: text::BufferSnapshot,
    operations: Option<Arc<dyn DiffOperations>>,
    viewer_overrides: HashMap<EntityId, (AnyWeakEntity, WhitespaceDiffMode)>,
    recalculate_override_task: Task<()>,
    owns_overrides: bool,
    settings_language: Option<Arc<Language>>,
    /// `DiffChanged` events this diff has emitted.
    diff_changed_events: usize,
    /// `DiffChanged` events the secondary diff has delivered to this diff, in
    /// emission order.
    secondary_events_heard: usize,
    /// The secondary diff's event whose change this diff already included in
    /// its own `DiffChanged`, so the subscription does not report it again.
    secondary_event_reported: Option<usize>,
    _secondary_subscription: Option<Subscription>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunkSelection {
    pub buffer_range: Range<Anchor>,
    pub diff_base_byte_range: Range<usize>,
    pub whitespace_diff_filter: WhitespaceDiffFilter,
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
    /// Resolves once the change is written. An error means the hunks were not
    /// staged.
    fn stage(
        &self,
        _diff: Entity<BufferDiff>,
        _buffer: Option<Entity<language::Buffer>>,
        _hunks: Vec<DiffHunkSelection>,
        _cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        Task::ready(Ok(()))
    }
    /// Resolves once the change is written. An error means the hunks were not
    /// unstaged.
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
    whitespace_diff_mode: WhitespaceDiffMode,
    word_diff_enabled: bool,
    /// The language whose settings and word characters the hunks were
    /// computed with: the base text's, or the settings language when the base
    /// text has none.
    language: Option<LanguageName>,
    whitespace_hunks: Option<SumTree<InternalDiffHunk>>,
    alignment_hunks: Option<SumTree<InternalDiffHunk>>,
    override_diffs: Vec<WhitespaceModeDiff>,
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
            .field("whitespace_diff_mode", &self.whitespace_diff_mode)
            .field("word_diff_enabled", &self.word_diff_enabled)
            .field("override_diffs_len", &self.override_diffs.len())
            .field("remote_id", &self.base_text.remote_id())
            .field("secondary_diff", &self.secondary_diff)
            .finish()
    }
}

#[derive(Clone)]
pub struct BufferDiffUpdate {
    hunks: SumTree<InternalDiffHunk>,
    whitespace_diff_mode: WhitespaceDiffMode,
    word_diff_enabled: bool,
    language: Option<LanguageName>,
    whitespace_hunks: Option<SumTree<InternalDiffHunk>>,
    alignment_hunks: Option<SumTree<InternalDiffHunk>>,
    override_diffs: Vec<WhitespaceModeDiff>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiffHunkStatus {
    pub kind: DiffHunkStatusKind,
    pub secondary: DiffHunkSecondaryStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffHunkStatusKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
/// Diff of Working Copy vs Index
/// aka 'is this hunk staged or not'
pub enum DiffHunkSecondaryStatus {
    /// Unstaged
    HasSecondaryHunk,
    /// Partially staged
    OverlapsWithSecondaryHunk,
    /// Staged
    NoSecondaryHunk,
    /// We are unstaging
    SecondaryHunkAdditionPending,
    /// We are stagind
    SecondaryHunkRemovalPending,
}

/// A diff hunk resolved to rows in the buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    /// The buffer range as points.
    pub range: Range<Point>,
    /// The range in the buffer to which this hunk corresponds.
    pub buffer_range: Range<Anchor>,
    /// The range in the buffer's diff base text to which this hunk corresponds.
    pub diff_base_byte_range: Range<usize>,
    pub secondary_status: DiffHunkSecondaryStatus,
    // Anchors representing the word diff locations in the active buffer
    pub buffer_word_diffs: Vec<Range<Anchor>>,
    // Offsets relative to the start of the deleted diff that represent word diff locations
    pub base_word_diffs: Vec<Range<usize>>,
}

/// We store [`InternalDiffHunk`]s internally so we don't need to store the additional row range.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InternalDiffHunk {
    buffer_range: Range<Anchor>,
    diff_base_byte_range: Range<usize>,
    diff_base_point_range: Range<Point>,
    base_word_diffs: Vec<Range<usize>>,
    buffer_word_diffs: Vec<Range<Anchor>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingHunk {
    buffer_range: Range<Anchor>,
    diff_base_byte_range: Range<usize>,
    buffer_version: clock::Global,
    sense: PendingSense,
}

impl PendingHunk {
    pub fn new(
        buffer_range: Range<Anchor>,
        diff_base_byte_range: Range<usize>,
        buffer_version: clock::Global,
        sense: PendingSense,
    ) -> Self {
        Self {
            buffer_range,
            diff_base_byte_range,
            buffer_version,
            sense,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingSense {
    /// Override the secondary status of the matched hunk (used by the
    /// uncommitted diff to show a hunk as staging/unstaging in place).
    SetSecondaryStatus { stage: bool },
    /// Suppress the matched hunk entirely (used by the unstaged/staged diffs so
    /// that a hunk disappears the moment it is staged/unstaged).
    Suppress,
}

#[derive(Debug, Clone)]
pub struct DiffHunkSummary {
    buffer_range: Range<Anchor>,
    diff_base_byte_range: Range<usize>,
    added_rows: u32,
    removed_rows: u32,
}

impl sum_tree::Item for InternalDiffHunk {
    type Summary = DiffHunkSummary;

    fn summary(&self, buffer: &text::BufferSnapshot) -> Self::Summary {
        let buffer_start = self.buffer_range.start.to_point(buffer);
        let buffer_end = self.buffer_range.end.to_point(buffer);
        DiffHunkSummary {
            buffer_range: self.buffer_range.clone(),
            diff_base_byte_range: self.diff_base_byte_range.clone(),
            added_rows: buffer_end.row.saturating_sub(buffer_start.row),
            removed_rows: self
                .diff_base_point_range
                .end
                .row
                .saturating_sub(self.diff_base_point_range.start.row),
        }
    }
}

impl sum_tree::Item for PendingHunk {
    type Summary = DiffHunkSummary;

    fn summary(&self, _cx: &text::BufferSnapshot) -> Self::Summary {
        DiffHunkSummary {
            buffer_range: self.buffer_range.clone(),
            diff_base_byte_range: self.diff_base_byte_range.clone(),
            added_rows: 0,
            removed_rows: 0,
        }
    }
}

impl sum_tree::Summary for DiffHunkSummary {
    type Context<'a> = &'a text::BufferSnapshot;

    fn zero(buffer: &text::BufferSnapshot) -> Self {
        DiffHunkSummary {
            buffer_range: Anchor::min_min_range_for_buffer(buffer.remote_id()),
            diff_base_byte_range: 0..0,
            added_rows: 0,
            removed_rows: 0,
        }
    }

    fn add_summary(&mut self, other: &Self, buffer: Self::Context<'_>) {
        self.buffer_range.start = *self
            .buffer_range
            .start
            .min(&other.buffer_range.start, buffer);
        self.buffer_range.end = *self.buffer_range.end.max(&other.buffer_range.end, buffer);

        self.diff_base_byte_range.start = self
            .diff_base_byte_range
            .start
            .min(other.diff_base_byte_range.start);
        self.diff_base_byte_range.end = self
            .diff_base_byte_range
            .end
            .max(other.diff_base_byte_range.end);

        self.added_rows += other.added_rows;
        self.removed_rows += other.removed_rows;
    }
}

impl sum_tree::SeekTarget<'_, DiffHunkSummary, DiffHunkSummary> for Anchor {
    fn cmp(&self, cursor_location: &DiffHunkSummary, buffer: &text::BufferSnapshot) -> Ordering {
        if self
            .cmp(&cursor_location.buffer_range.start, buffer)
            .is_lt()
        {
            Ordering::Less
        } else if self.cmp(&cursor_location.buffer_range.end, buffer).is_gt() {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    }
}

impl sum_tree::SeekTarget<'_, DiffHunkSummary, DiffHunkSummary> for usize {
    fn cmp(&self, cursor_location: &DiffHunkSummary, _cx: &text::BufferSnapshot) -> Ordering {
        if *self < cursor_location.diff_base_byte_range.start {
            Ordering::Less
        } else if *self > cursor_location.diff_base_byte_range.end {
            Ordering::Greater
        } else {
            Ordering::Equal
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
        self.whitespace_diff_mode
    }

    pub fn word_diff_enabled(&self) -> bool {
        self.word_diff_enabled
    }

    pub fn effective_whitespace_diff_mode(
        &self,
        filter: WhitespaceDiffFilter,
    ) -> WhitespaceDiffMode {
        let mode = filter.effective_mode(self.whitespace_diff_mode);
        if self.has_whitespace_diff_mode(mode) {
            mode
        } else {
            WhitespaceDiffMode::None
        }
    }

    /// Whether this snapshot already holds the hunks `filter` asks for. Staging
    /// from a snapshot that does not would act on hunks the view hides.
    pub fn has_diff_for_whitespace_filter(&self, filter: WhitespaceDiffFilter) -> bool {
        self.has_whitespace_diff_mode(filter.effective_mode(self.whitespace_diff_mode))
    }

    /// Whether this diff, and its secondary when it has one, hold the hunks
    /// `filter` asks for in the same mode, so an action on this diff's hunks
    /// that also changes the secondary's base text follows what the view shows.
    pub fn is_ready_for_whitespace_filter(&self, filter: WhitespaceDiffFilter) -> bool {
        self.has_diff_for_whitespace_filter(filter)
            && self.secondary_diff.as_ref().is_none_or(|secondary| {
                secondary.has_diff_for_whitespace_filter(filter)
                    && secondary.effective_whitespace_diff_mode(filter)
                        == self.effective_whitespace_diff_mode(filter)
            })
    }

    pub fn has_whitespace_diff_mode(&self, mode: WhitespaceDiffMode) -> bool {
        mode == WhitespaceDiffMode::None
            || !self.base_text_exists
            || (mode == self.whitespace_diff_mode && self.whitespace_hunks.is_some())
            || self.override_diffs.iter().any(|entry| entry.mode == mode)
    }

    fn active_non_raw_modes(&self) -> Vec<WhitespaceDiffMode> {
        let mut modes = Vec::new();
        if self.whitespace_diff_mode != WhitespaceDiffMode::None && self.whitespace_hunks.is_some()
        {
            modes.push(self.whitespace_diff_mode);
        }
        for entry in &self.override_diffs {
            if entry.mode != WhitespaceDiffMode::None && !modes.contains(&entry.mode) {
                modes.push(entry.mode);
            }
        }
        modes
    }

    fn active_whitespace_modes(&self) -> Vec<WhitespaceDiffMode> {
        let mut modes = vec![WhitespaceDiffMode::None];
        modes.extend(self.active_non_raw_modes());
        modes
    }

    pub(crate) fn active_hunks_for_mode(
        &self,
        mode: WhitespaceDiffMode,
    ) -> &SumTree<InternalDiffHunk> {
        match mode {
            WhitespaceDiffMode::None => &self.hunks,
            mode if mode == self.whitespace_diff_mode => {
                self.whitespace_hunks.as_ref().unwrap_or(&self.hunks)
            }
            mode => self
                .override_diffs
                .iter()
                .find(|entry| entry.mode == mode)
                .map(|entry| &entry.whitespace_hunks)
                .unwrap_or(&self.hunks),
        }
    }

    pub(crate) fn active_alignment_hunks_for_mode(
        &self,
        mode: WhitespaceDiffMode,
    ) -> &SumTree<InternalDiffHunk> {
        match mode {
            WhitespaceDiffMode::None => &self.hunks,
            mode if mode == self.whitespace_diff_mode => self
                .alignment_hunks
                .as_ref()
                .or(self.whitespace_hunks.as_ref())
                .unwrap_or(&self.hunks),
            mode => self
                .override_diffs
                .iter()
                .find(|entry| entry.mode == mode)
                .map(|entry| &entry.alignment_hunks)
                .unwrap_or(&self.hunks),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty()
    }

    pub fn is_empty_for_whitespace_filter(&self, filter: WhitespaceDiffFilter) -> bool {
        self.active_hunks_for_mode(self.effective_whitespace_diff_mode(filter))
            .is_empty()
    }

    pub fn changed_row_counts(&self) -> (u32, u32) {
        self.changed_row_counts_for_whitespace_filter(WhitespaceDiffFilter::Disabled)
    }

    pub fn changed_row_counts_for_whitespace_filter(
        &self,
        filter: WhitespaceDiffFilter,
    ) -> (u32, u32) {
        let summary = self
            .active_hunks_for_mode(self.effective_whitespace_diff_mode(filter))
            .summary();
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

    fn original_buffer_snapshot(&self) -> &text::BufferSnapshot {
        &self.buffer_snapshot
    }

    #[ztracing::instrument(skip_all)]
    pub fn hunks_intersecting_range<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_intersecting_range_for_whitespace_filter(
            range,
            buffer,
            WhitespaceDiffFilter::Disabled,
        )
    }

    pub fn hunks_intersecting_range_for_whitespace_filter<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let unstaged_counterpart = self.secondary_diff.as_deref();
        let range = range.to_offset(buffer);
        let filter = move |summary: &DiffHunkSummary| {
            let summary_range = summary.buffer_range.to_offset(buffer);
            let before_start = summary_range.end < range.start;
            let after_end = summary_range.start > range.end;
            !before_start && !after_end
        };
        let effective_mode = self.effective_whitespace_diff_mode(whitespace_filter);
        self.hunks_intersecting_range_impl(
            self.active_hunks_for_mode(effective_mode),
            whitespace_filter,
            filter,
            buffer,
            unstaged_counterpart,
        )
    }

    /// Like [`hunks_intersecting_range`], but ignores optimistic pending hunks
    /// (both secondary-status overrides and suppressions) and does not compute a
    /// secondary status.
    pub fn raw_hunks_intersecting_range<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.raw_hunks_intersecting_range_for_whitespace_filter(
            range,
            buffer,
            WhitespaceDiffFilter::Disabled,
        )
    }

    pub fn raw_hunks_intersecting_range_for_whitespace_filter<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let range = range.to_offset(buffer);
        let filter = move |summary: &DiffHunkSummary| {
            let summary_range = summary.buffer_range.to_offset(buffer);
            !(summary_range.end < range.start) && !(summary_range.start > range.end)
        };
        let effective_mode = self.effective_whitespace_diff_mode(whitespace_filter);
        self.active_hunks_for_mode(effective_mode)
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
        self.base_text_range_for_buffer_range_for_whitespace_filter(
            range,
            buffer,
            WhitespaceDiffFilter::Disabled,
        )
    }

    pub fn base_text_range_for_buffer_range_for_whitespace_filter(
        &self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
        filter: WhitespaceDiffFilter,
    ) -> Range<usize> {
        let effective_mode = self.effective_whitespace_diff_mode(filter);
        if effective_mode == WhitespaceDiffMode::None {
            let point_range = range.to_point(buffer);
            let patch = self.patch_for_buffer_range_impl(
                point_range.start..=point_range.end,
                buffer,
                WhitespaceDiffFilter::Disabled,
            );
            let start_point = patch.edit_for_old_position(point_range.start).new.start;
            let end_point = patch.edit_for_old_position(point_range.end).new.end;
            let base_text = self.base_text();
            let start = base_text.point_to_offset(start_point.min(base_text.max_point()));
            let end = base_text.point_to_offset(end_point.min(base_text.max_point()));
            return start.min(end)..end;
        }

        let active_hunks = self.active_hunks_for_mode(effective_mode);
        let alignment_hunks = self.active_alignment_hunks_for_mode(effective_mode);
        base_text_range_for_buffer_range_whitespace(
            self,
            active_hunks,
            alignment_hunks,
            range,
            buffer,
        )
    }

    pub fn hunks_intersecting_range_rev<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_intersecting_range_rev_for_whitespace_filter(
            range,
            buffer,
            WhitespaceDiffFilter::Disabled,
        )
    }

    pub fn hunks_intersecting_range_rev_for_whitespace_filter<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.buffer_range.end.cmp(&range.start, buffer).is_lt();
            let after_end = summary.buffer_range.start.cmp(&range.end, buffer).is_gt();
            !before_start && !after_end
        };
        let effective_mode = self.effective_whitespace_diff_mode(whitespace_filter);
        self.hunks_intersecting_range_rev_impl(
            self.active_hunks_for_mode(effective_mode),
            filter,
            buffer,
        )
    }

    pub fn hunks_intersecting_base_text_range<'a>(
        &'a self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_intersecting_base_text_range_for_whitespace_filter(
            range,
            main_buffer,
            WhitespaceDiffFilter::Disabled,
        )
    }

    pub fn hunks_intersecting_base_text_range_for_whitespace_filter<'a>(
        &'a self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let unstaged_counterpart = self.secondary_diff.as_deref();
        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.diff_base_byte_range.end < range.start;
            let after_end = summary.diff_base_byte_range.start > range.end;
            !before_start && !after_end
        };
        let effective_mode = self.effective_whitespace_diff_mode(whitespace_filter);
        self.hunks_intersecting_range_impl(
            self.active_hunks_for_mode(effective_mode),
            whitespace_filter,
            filter,
            main_buffer,
            unstaged_counterpart,
        )
    }

    pub fn hunks_intersecting_base_text_range_rev<'a>(
        &'a self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_intersecting_base_text_range_rev_for_whitespace_filter(
            range,
            main_buffer,
            WhitespaceDiffFilter::Disabled,
        )
    }

    pub fn hunks_intersecting_base_text_range_rev_for_whitespace_filter<'a>(
        &'a self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.diff_base_byte_range.end.cmp(&range.start).is_lt();
            let after_end = summary.diff_base_byte_range.start.cmp(&range.end).is_gt();
            !before_start && !after_end
        };
        let effective_mode = self.effective_whitespace_diff_mode(whitespace_filter);
        self.hunks_intersecting_range_rev_impl(
            self.active_hunks_for_mode(effective_mode),
            filter,
            main_buffer,
        )
    }

    pub fn hunks<'a>(
        &'a self,
        buffer_snapshot: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_for_whitespace_filter(buffer_snapshot, WhitespaceDiffFilter::Disabled)
    }

    pub fn hunks_for_whitespace_filter<'a>(
        &'a self,
        buffer_snapshot: &'a text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_intersecting_range_for_whitespace_filter(
            Anchor::min_max_range_for_buffer(buffer_snapshot.remote_id()),
            buffer_snapshot,
            whitespace_filter,
        )
    }

    pub fn hunks_in_row_range<'a>(
        &'a self,
        range: Range<u32>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_in_row_range_for_whitespace_filter(range, buffer, WhitespaceDiffFilter::Disabled)
    }

    pub fn hunks_in_row_range_for_whitespace_filter<'a>(
        &'a self,
        range: Range<u32>,
        buffer: &'a text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let start = buffer.anchor_before(Point::new(range.start, 0));
        let end = buffer.anchor_after(Point::new(range.end, 0));
        self.hunks_intersecting_range_for_whitespace_filter(start..end, buffer, whitespace_filter)
    }

    pub fn range_to_hunk_range(
        &self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
    ) -> (Option<Range<Anchor>>, Option<Range<usize>>) {
        self.range_to_hunk_range_for_whitespace_filter(
            range,
            buffer,
            WhitespaceDiffFilter::Disabled,
        )
    }

    /// The range of this diff's hunks, in every whitespace mode it holds, whose
    /// secondary status a change of the secondary diff over
    /// `secondary_changed_range` can affect.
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
                .range_to_hunk_range_for_whitespace_filter(
                    secondary_changed_range.clone(),
                    buffer,
                    WhitespaceDiffFilter::Override(*mode),
                );
            union_optional_anchor_ranges(&mut hunk_range, mode_hunk_range, buffer);
            union_optional_byte_ranges(&mut base_range, mode_base_range);
        }
        (hunk_range, base_range)
    }

    pub fn range_to_hunk_range_for_whitespace_filter(
        &self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> (Option<Range<Anchor>>, Option<Range<usize>>) {
        let first_hunk = self
            .hunks_intersecting_range_for_whitespace_filter(
                range.clone(),
                buffer,
                whitespace_filter,
            )
            .next();
        let last_hunk = self
            .hunks_intersecting_range_rev_for_whitespace_filter(range, buffer, whitespace_filter)
            .next();
        let range = first_hunk
            .as_ref()
            .zip(last_hunk.as_ref())
            .map(|(first, last)| first.buffer_range.start..last.buffer_range.end);
        let base_text_range = first_hunk
            .zip(last_hunk)
            .map(|(first, last)| first.diff_base_byte_range.start..last.diff_base_byte_range.end);
        (range, base_text_range)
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

    /// Returns the last hunk whose start is less than or equal to the given position.
    fn hunk_before_base_text_offset<'a>(
        &self,
        target: usize,
        cursor: &mut sum_tree::Cursor<'a, '_, InternalDiffHunk, DiffHunkSummary>,
    ) -> Option<&'a InternalDiffHunk> {
        cursor.seek_forward(&target, Bias::Left);
        if cursor
            .item()
            .is_none_or(|hunk| target < hunk.diff_base_byte_range.start)
        {
            cursor.prev();
        }
        cursor
            .item()
            .filter(|hunk| target >= hunk.diff_base_byte_range.start)
    }

    fn hunk_before_buffer_anchor<'a>(
        &self,
        target: Anchor,
        cursor: &mut sum_tree::Cursor<'a, '_, InternalDiffHunk, DiffHunkSummary>,
        buffer: &text::BufferSnapshot,
    ) -> Option<&'a InternalDiffHunk> {
        cursor.seek_forward(&target, Bias::Left);
        if cursor
            .item()
            .is_none_or(|hunk| target.cmp(&hunk.buffer_range.start, buffer).is_lt())
        {
            cursor.prev();
        }
        cursor
            .item()
            .filter(|hunk| target.cmp(&hunk.buffer_range.start, buffer).is_ge())
    }

    pub fn patch_for_buffer_range_for_whitespace_filter<'a>(
        &'a self,
        range: RangeInclusive<Point>,
        buffer: &'a text::BufferSnapshot,
        filter: WhitespaceDiffFilter,
    ) -> Patch<Point> {
        self.patch_for_buffer_range_impl(range, buffer, filter)
    }

    fn patch_for_buffer_range_impl<'a>(
        &'a self,
        range: RangeInclusive<Point>,
        buffer: &'a text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> Patch<Point> {
        if !self.base_text_exists {
            return Patch::new(vec![Edit {
                old: Point::zero()..buffer.max_point(),
                new: Point::zero()..Point::zero(),
            }]);
        }

        let mut edits_since_diff = Patch::new(
            buffer
                .edits_since::<Point>(&self.buffer_snapshot.version)
                .collect::<Vec<_>>(),
        );
        edits_since_diff.invert();

        let mut start_point = edits_since_diff.old_to_new(*range.start());
        if let Some(first_edit) = edits_since_diff.edits().first() {
            start_point = start_point.min(first_edit.new.start);
        }

        let original_snapshot = self.original_buffer_snapshot();
        let base_text = self.base_text();
        let effective_mode = self.effective_whitespace_diff_mode(whitespace_filter);
        let hunks = self.active_alignment_hunks_for_mode(effective_mode);
        let separate_touching = effective_mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;

        let mut cursor = hunks.cursor(original_snapshot);
        self.hunk_before_buffer_anchor(
            original_snapshot.anchor_before(start_point),
            &mut cursor,
            original_snapshot,
        );
        if cursor.item().is_none() {
            cursor.next();
        }

        let mut hunk_patch = Vec::new();
        let mut last_can_trim_end = false;
        if let Some(previous_hunk) = cursor.prev_item() {
            let can_trim_end = if separate_touching {
                prev_alignment_hunk_can_trim(
                    &cursor,
                    previous_hunk,
                    original_snapshot,
                    base_text,
                    false,
                )
            } else {
                true
            };
            hunk_patch.push(Edit {
                old: Point::zero()..previous_hunk.buffer_range.end.to_point(original_snapshot),
                new: Point::zero()..previous_hunk.diff_base_byte_range.end.to_point(base_text),
            });
            last_can_trim_end = can_trim_end;
        }

        let mut range_end = edits_since_diff.old_to_new(*range.end());
        if let Some(last_edit) = edits_since_diff.edits().last() {
            range_end = range_end.max(last_edit.new.end);
        }
        let range_end = original_snapshot.anchor_before(range_end);

        while let Some(hunk) = cursor.item()
            && hunk
                .buffer_range
                .start
                .cmp(&range_end, original_snapshot)
                .is_le()
        {
            let old = hunk.buffer_range.to_point(original_snapshot);
            let new = hunk.diff_base_byte_range.to_point(base_text);
            let can_trim_end = old.start < old.end && new.start < new.end;
            push_disjoint_alignment_edit(
                &mut hunk_patch,
                &mut last_can_trim_end,
                Edit { old, new },
                can_trim_end,
                separate_touching,
                original_snapshot,
                base_text,
            );
            cursor.next();
        }

        if separate_touching {
            while let Some(hunk) = cursor.item() {
                let Some(last) = hunk_patch.last_mut() else {
                    break;
                };
                let old = hunk.buffer_range.to_point(original_snapshot);
                let new = hunk.diff_base_byte_range.to_point(base_text);
                if last.old.end < old.start && last.new.end < new.start {
                    break;
                }
                let mut next = Edit { old, new };
                if separate_touching_edits(
                    last,
                    &mut last_can_trim_end,
                    &mut next,
                    original_snapshot,
                    base_text,
                ) {
                    break;
                }
                last.old.end = last.old.end.max(next.old.end);
                last.new.end = last.new.end.max(next.new.end);
                last_can_trim_end = last.old.start < last.old.end && last.new.start < last.new.end;
                cursor.next();
            }
        }

        edits_since_diff.compose(hunk_patch)
    }

    #[cfg(test)]
    pub(crate) fn patch_for_buffer_range_naive<'a>(
        &'a self,
        buffer: &'a text::BufferSnapshot,
    ) -> Patch<Point> {
        let original_snapshot = self.original_buffer_snapshot();
        let base_text = self.base_text();
        let separate_touching =
            self.whitespace_diff_mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;

        let edits_since: Vec<Edit<Point>> = buffer
            .edits_since::<Point>(original_snapshot.version())
            .collect();
        let mut inverted_edits_since = Patch::new(edits_since);
        inverted_edits_since.invert();

        let mut hunk_edits = Vec::new();
        let mut last_can_trim_end = false;
        for hunk in self
            .active_alignment_hunks_for_mode(
                self.effective_whitespace_diff_mode(WhitespaceDiffFilter::FollowSettings),
            )
            .iter()
        {
            let old_start = hunk.buffer_range.start.to_point(original_snapshot);
            let old_end = hunk.buffer_range.end.to_point(original_snapshot);
            let new_start = base_text.offset_to_point(hunk.diff_base_byte_range.start);
            let new_end = base_text.offset_to_point(hunk.diff_base_byte_range.end);
            let can_trim_end = old_start < old_end && new_start < new_end;
            push_disjoint_alignment_edit(
                &mut hunk_edits,
                &mut last_can_trim_end,
                Edit {
                    old: old_start..old_end,
                    new: new_start..new_end,
                },
                can_trim_end,
                separate_touching,
                original_snapshot,
                base_text,
            );
        }
        if !self.base_text_exists && self.hunks.is_empty() {
            hunk_edits.push(Edit {
                old: Point::zero()..original_snapshot.max_point(),
                new: Point::zero()..Point::zero(),
            });
        }
        inverted_edits_since.compose(hunk_edits)
    }

    pub fn patch_for_base_text_range_for_whitespace_filter<'a>(
        &'a self,
        range: RangeInclusive<Point>,
        buffer: &'a text::BufferSnapshot,
        whitespace_filter: WhitespaceDiffFilter,
    ) -> Patch<Point> {
        if !self.base_text_exists {
            return Patch::new(vec![Edit {
                old: Point::zero()..Point::zero(),
                new: Point::zero()..buffer.max_point(),
            }]);
        }

        let edits_since_diff = buffer
            .edits_since::<Point>(&self.buffer_snapshot.version)
            .collect::<Vec<_>>();

        let original_snapshot = self.original_buffer_snapshot();
        let base_text = self.base_text();
        let effective_mode = self.effective_whitespace_diff_mode(whitespace_filter);
        let separate_touching = effective_mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;
        let mut hunk_patch = Vec::new();
        let mut last_can_trim_end = false;
        let hunks = self.active_alignment_hunks_for_mode(effective_mode);
        let mut cursor = hunks.cursor(original_snapshot);
        let hunk_before =
            self.hunk_before_base_text_offset(range.start().to_offset(base_text), &mut cursor);

        if let Some(first_edit) = edits_since_diff.first()
            && hunk_before.map_or_else(
                || {
                    cursor.prev_item().is_some_and(|last_hunk| {
                        last_hunk.buffer_range.end.to_point(original_snapshot)
                            >= first_edit.old.start
                    })
                },
                |hunk| hunk.buffer_range.start.to_point(original_snapshot) >= first_edit.old.start,
            )
        {
            cursor.reset();
            self.hunk_before_buffer_anchor(
                original_snapshot.anchor_before(first_edit.old.start),
                &mut cursor,
                original_snapshot,
            );
        }
        if cursor.item().is_none() {
            cursor.next();
        }
        if let Some(previous_hunk) = cursor.prev_item() {
            let can_trim_end = if separate_touching {
                prev_alignment_hunk_can_trim(
                    &cursor,
                    previous_hunk,
                    original_snapshot,
                    base_text,
                    true,
                )
            } else {
                true
            };
            hunk_patch.push(Edit {
                old: Point::zero()..previous_hunk.diff_base_byte_range.end.to_point(base_text),
                new: Point::zero()..previous_hunk.buffer_range.end.to_point(original_snapshot),
            });
            last_can_trim_end = can_trim_end;
        }
        let range_end = range.end().to_offset(base_text);
        while let Some(hunk) = cursor.item()
            && (hunk.diff_base_byte_range.start <= range_end
                || edits_since_diff.last().is_some_and(|last_edit| {
                    hunk.buffer_range.start.to_point(original_snapshot) <= last_edit.old.end
                }))
        {
            let old = hunk.diff_base_byte_range.to_point(base_text);
            let new = hunk.buffer_range.to_point(original_snapshot);
            let can_trim_end = old.start < old.end && new.start < new.end;
            push_disjoint_alignment_edit(
                &mut hunk_patch,
                &mut last_can_trim_end,
                Edit { old, new },
                can_trim_end,
                separate_touching,
                base_text,
                original_snapshot,
            );
            cursor.next();
        }

        if separate_touching {
            while let Some(hunk) = cursor.item() {
                let Some(last) = hunk_patch.last_mut() else {
                    break;
                };
                let old = hunk.diff_base_byte_range.to_point(base_text);
                let new = hunk.buffer_range.to_point(original_snapshot);
                if last.old.end < old.start && last.new.end < new.start {
                    break;
                }
                let mut next = Edit { old, new };
                if separate_touching_edits(
                    last,
                    &mut last_can_trim_end,
                    &mut next,
                    base_text,
                    original_snapshot,
                ) {
                    break;
                }
                last.old.end = last.old.end.max(next.old.end);
                last.new.end = last.new.end.max(next.new.end);
                last_can_trim_end = last.old.start < last.old.end && last.new.start < last.new.end;
                cursor.next();
            }
        }

        Patch::new(hunk_patch).compose(edits_since_diff)
    }

    #[cfg(test)]
    pub(crate) fn patch_for_base_text_range_naive<'a>(
        &'a self,
        buffer: &'a text::BufferSnapshot,
    ) -> Patch<Point> {
        let original_snapshot = self.original_buffer_snapshot();
        let base_text = self.base_text();
        let separate_touching =
            self.whitespace_diff_mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;

        let mut hunk_edits: Vec<Edit<Point>> = Vec::new();
        let mut last_can_trim_end = false;
        for hunk in self
            .active_alignment_hunks_for_mode(
                self.effective_whitespace_diff_mode(WhitespaceDiffFilter::FollowSettings),
            )
            .iter()
        {
            let old_start = base_text.offset_to_point(hunk.diff_base_byte_range.start);
            let old_end = base_text.offset_to_point(hunk.diff_base_byte_range.end);
            let new_start = hunk.buffer_range.start.to_point(original_snapshot);
            let new_end = hunk.buffer_range.end.to_point(original_snapshot);
            let can_trim_end = old_start < old_end && new_start < new_end;
            push_disjoint_alignment_edit(
                &mut hunk_edits,
                &mut last_can_trim_end,
                Edit {
                    old: old_start..old_end,
                    new: new_start..new_end,
                },
                can_trim_end,
                separate_touching,
                base_text,
                original_snapshot,
            );
        }
        if !self.base_text_exists && hunk_edits.is_empty() {
            hunk_edits.push(Edit {
                old: Point::zero()..Point::zero(),
                new: Point::zero()..original_snapshot.max_point(),
            });
        }
        let hunk_patch = Patch::new(hunk_edits);

        hunk_patch.compose(buffer.edits_since::<Point>(original_snapshot.version()))
    }

    pub fn buffer_point_to_base_text_range_for_whitespace_filter(
        &self,
        point: Point,
        buffer: &text::BufferSnapshot,
        filter: WhitespaceDiffFilter,
    ) -> Range<Point> {
        let patch =
            self.patch_for_buffer_range_for_whitespace_filter(point..=point, buffer, filter);
        let edit = patch.edit_for_old_position(point);
        edit.new
    }

    pub fn buffer_point_to_base_text_point_for_whitespace_filter(
        &self,
        point: Point,
        buffer: &text::BufferSnapshot,
        filter: WhitespaceDiffFilter,
    ) -> Point {
        let patch =
            self.patch_for_buffer_range_for_whitespace_filter(point..=point, buffer, filter);
        let edit = patch.edit_for_old_position(point);
        if point == edit.old.end {
            edit.new.end
        } else {
            edit.new.start
        }
    }

    pub fn base_text_point_to_buffer_point_for_whitespace_filter(
        &self,
        point: Point,
        buffer: &text::BufferSnapshot,
        filter: WhitespaceDiffFilter,
    ) -> Point {
        let patch =
            self.patch_for_base_text_range_for_whitespace_filter(point..=point, buffer, filter);
        let edit = patch.edit_for_old_position(point);
        if point == edit.old.end {
            edit.new.end
        } else {
            edit.new.start
        }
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
        self.uncommitted_index_edits(
            unstaged_diff,
            stage,
            hunks,
            buffer,
            file_exists,
            WhitespaceDiffFilter::Disabled,
        )
    }

    /// Refuses while either diff lacks the hunks `filter` asks for, or the two
    /// resolve it to different modes: the edits would then follow hunks the
    /// view does not show.
    pub fn compute_uncommitted_index_edits_for_whitespace_filter(
        &self,
        unstaged_diff: &Self,
        stage: bool,
        hunks: &[DiffHunk],
        buffer: &text::BufferSnapshot,
        file_exists: bool,
        filter: WhitespaceDiffFilter,
    ) -> Result<(Option<Vec<(Range<usize>, Arc<str>)>>, Vec<PendingHunk>), WhitespaceModePending>
    {
        if !self.has_diff_for_whitespace_filter(filter)
            || !unstaged_diff.has_diff_for_whitespace_filter(filter)
            || self.effective_whitespace_diff_mode(filter)
                != unstaged_diff.effective_whitespace_diff_mode(filter)
        {
            return Err(WhitespaceModePending);
        }
        Ok(self.uncommitted_index_edits(unstaged_diff, stage, hunks, buffer, file_exists, filter))
    }

    fn uncommitted_index_edits(
        &self,
        unstaged_diff: &Self,
        stage: bool,
        hunks: &[DiffHunk],
        buffer: &text::BufferSnapshot,
        file_exists: bool,
        filter: WhitespaceDiffFilter,
    ) -> (Option<Vec<(Range<usize>, Arc<str>)>>, Vec<PendingHunk>) {
        let head_text = self
            .base_text_exists
            .then(|| self.base_text.as_rope().clone());
        let index_text = unstaged_diff
            .base_text_exists
            .then(|| unstaged_diff.base_text.as_rope().clone());
        let sense = PendingSense::SetSecondaryStatus { stage };
        let version = buffer.version().clone();

        // If the file doesn't exist in either HEAD or the index, then the
        // entire file must be either created or deleted in the index.
        let (index_text, head_text) = match (index_text, head_text) {
            (Some(index_text), Some(head_text)) if file_exists || !stage => (index_text, head_text),
            (index_text, head_text) => {
                let index_len = index_text.as_ref().map_or(0, |rope| rope.len());
                let new_index_text: Option<Rope> = if stage {
                    log::debug!("stage all");
                    file_exists.then(|| buffer.as_rope().clone())
                } else {
                    log::debug!("unstage all");
                    head_text
                };

                let pending = vec![PendingHunk::new(
                    Anchor::min_max_range_for_buffer(buffer.remote_id()),
                    0..index_len,
                    version,
                    sense,
                )];
                let edits =
                    new_index_text.map(|rope| vec![(0..index_len, Arc::from(rope.to_string()))]);
                return (edits, pending);
            }
        };

        let mut edits = Vec::<(Range<usize>, Arc<str>)>::new();
        let mut pending = Vec::<PendingHunk>::new();

        // Process only the hunks the user acted on, skipping any already in the
        // desired state.
        let mut hunks_iter = hunks
            .iter()
            .filter(|hunk| {
                !((stage && hunk.secondary_status == DiffHunkSecondaryStatus::NoSecondaryHunk)
                    || (!stage
                        && hunk.secondary_status == DiffHunkSecondaryStatus::HasSecondaryHunk))
            })
            .peekable();

        if self.effective_whitespace_diff_mode(filter) != WhitespaceDiffMode::None {
            push_whitespace_uncommitted_index_edits(
                self,
                unstaged_diff,
                filter,
                stage,
                hunks_iter,
                buffer,
                &head_text,
                &index_text,
                &version,
                sense,
                &mut edits,
                &mut pending,
            );
            return (Some(edits), pending);
        }

        let mut unstaged_hunk_cursor = unstaged_diff.hunks.cursor::<DiffHunkSummary>(buffer);
        unstaged_hunk_cursor.next();

        let mut prev_unstaged_hunk_buffer_end = 0;
        let mut prev_unstaged_hunk_base_text_end = 0;

        while let Some(hunk) = hunks_iter.next() {
            let buffer_range = hunk.buffer_range.clone();
            let diff_base_byte_range = hunk.diff_base_byte_range.clone();
            pending.push(PendingHunk::new(
                buffer_range.clone(),
                diff_base_byte_range.clone(),
                version.clone(),
                sense,
            ));

            // Advance unstaged_hunk_cursor to skip unstaged hunks before current hunk
            let skipped_unstaged = unstaged_hunk_cursor.slice(&buffer_range.start, Bias::Left);

            if let Some(unstaged_hunk) = skipped_unstaged.last() {
                prev_unstaged_hunk_base_text_end = unstaged_hunk.diff_base_byte_range.end;
                prev_unstaged_hunk_buffer_end = unstaged_hunk.buffer_range.end.to_offset(buffer);
            }

            // Find where this hunk is in the index if it doesn't overlap
            let mut buffer_offset_range = buffer_range.to_offset(buffer);
            let start_overshoot = buffer_offset_range.start - prev_unstaged_hunk_buffer_end;
            let mut index_start = prev_unstaged_hunk_base_text_end + start_overshoot;

            loop {
                // Merge this hunk with any overlapping unstaged hunks.
                if let Some(unstaged_hunk) = unstaged_hunk_cursor.item() {
                    let unstaged_hunk_offset_range = unstaged_hunk.buffer_range.to_offset(buffer);
                    if unstaged_hunk_offset_range.start <= buffer_offset_range.end {
                        prev_unstaged_hunk_base_text_end = unstaged_hunk.diff_base_byte_range.end;
                        prev_unstaged_hunk_buffer_end = unstaged_hunk_offset_range.end;

                        index_start = index_start.min(unstaged_hunk.diff_base_byte_range.start);
                        buffer_offset_range.start = buffer_offset_range
                            .start
                            .min(unstaged_hunk_offset_range.start);
                        buffer_offset_range.end =
                            buffer_offset_range.end.max(unstaged_hunk_offset_range.end);

                        unstaged_hunk_cursor.next();
                        continue;
                    }
                }

                // If any unstaged hunks were merged, then subsequent acted-on hunks
                // may now overlap this hunk. Merge them.
                if let Some(next_hunk) = hunks_iter.peek() {
                    let next_hunk_offset_range = next_hunk.buffer_range.to_offset(buffer);
                    if next_hunk_offset_range.start <= buffer_offset_range.end {
                        buffer_offset_range.end =
                            buffer_offset_range.end.max(next_hunk_offset_range.end);
                        let merged_hunk = hunks_iter.next().expect("peeked hunk exists");
                        pending.push(PendingHunk::new(
                            merged_hunk.buffer_range.clone(),
                            merged_hunk.diff_base_byte_range.clone(),
                            version.clone(),
                            sense,
                        ));
                        continue;
                    }
                }

                break;
            }

            let end_overshoot = buffer_offset_range
                .end
                .saturating_sub(prev_unstaged_hunk_buffer_end);
            let index_end = prev_unstaged_hunk_base_text_end + end_overshoot;

            // Clamp to the index text bounds. The overshoot mapping assumes that
            // text between unstaged hunks is identical in the buffer and index.
            // When the buffer has been edited since the diff was computed, anchor
            // positions shift while diff_base_byte_range values don't, which can
            // cause index_end to exceed index_text.len().
            // See `test_stage_all_with_stale_buffer` which would hit an assert
            // without these min calls
            let index_end = index_end.min(index_text.len());
            let index_start = index_start.min(index_end);
            let index_byte_range = index_start..index_end;

            let replacement_text: Arc<str> = if stage {
                log::debug!("staging hunk {:?}", buffer_offset_range);
                Arc::from(
                    buffer
                        .text_for_range(buffer_offset_range)
                        .collect::<String>(),
                )
            } else {
                log::debug!("unstaging hunk {:?}", buffer_offset_range);
                Arc::from(
                    head_text
                        .chunks_in_range(diff_base_byte_range)
                        .collect::<String>(),
                )
            };

            // Distinct worktree hunks can project to touching index ranges
            // (e.g. a staged deletion ending exactly where the next hunk's
            // index position starts). Merge them so the edit list stays
            // strictly disjoint, which the pending-edit eviction logic relies
            // on to not evict one of these edits when the other is inserted.
            push_disjoint_index_edit(&mut edits, index_byte_range, replacement_text);
        }

        #[cfg(debug_assertions)]
        debug_assert_index_edits_disjoint(&edits);

        (Some(edits), pending)
    }
}

fn push_disjoint_index_edit(
    edits: &mut Vec<(Range<usize>, Arc<str>)>,
    index_byte_range: Range<usize>,
    replacement_text: Arc<str>,
) {
    if let Some((last_range, last_text)) = edits.last_mut()
        && index_byte_range.start <= last_range.end
    {
        debug_assert!(index_byte_range.start == last_range.end);
        debug_assert!(index_byte_range.end >= last_range.end);
        last_range.end = index_byte_range.end;
        let mut merged_text = String::with_capacity(last_text.len() + replacement_text.len());
        merged_text.push_str(last_text);
        merged_text.push_str(&replacement_text);
        *last_text = Arc::from(merged_text);
    } else {
        edits.push((index_byte_range, replacement_text));
    }
}

#[cfg(debug_assertions)]
fn debug_assert_index_edits_disjoint(edits: &[(Range<usize>, Arc<str>)]) {
    for window in edits.windows(2) {
        let (range_a, range_b) = (&window[0].0, &window[1].0);
        debug_assert!(
            range_a.end < range_b.start,
            "index edits out of order or overlapping: {:?}",
            edits
                .iter()
                .map(|(range, text)| (range.clone(), text.len()))
                .collect::<Vec<_>>()
        );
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

impl BufferDiffSnapshot {
    fn hunks_intersecting_range_impl<'a>(
        &'a self,
        hunks: &'a SumTree<InternalDiffHunk>,
        whitespace_filter: WhitespaceDiffFilter,
        filter: impl 'a + Fn(&DiffHunkSummary) -> bool,
        buffer: &'a text::BufferSnapshot,
        secondary: Option<&'a Self>,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let anchor_iter =
            hunks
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

        let mut pending_hunks_cursor = self.pending_hunks.cursor::<DiffHunkSummary>(buffer);
        pending_hunks_cursor.next();

        let effective_mode = self.effective_whitespace_diff_mode(whitespace_filter);
        let mut secondary_cursor = secondary.as_ref().map(|secondary| {
            let secondary_mode = secondary.effective_whitespace_diff_mode(whitespace_filter);
            let mut cursor = secondary
                .active_hunks_for_mode(secondary_mode)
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

                if let (Some(secondary_cursor), false) = (secondary_cursor.as_mut(), has_pending) {
                    if start_anchor
                        .cmp(&secondary_cursor.start().buffer_range.start, buffer)
                        .is_gt()
                    {
                        secondary_cursor.seek_forward(&start_anchor, Bias::Left);
                    }

                    let primary_is_empty = start_point == end_point;
                    let allow_boundary_touch =
                        effective_mode != WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;
                    let mut secondary_probe = secondary_cursor.clone();
                    while let Some(secondary_hunk) = secondary_probe.item() {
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

    fn hunks_intersecting_range_rev_impl<'a>(
        &'a self,
        hunks: &'a SumTree<InternalDiffHunk>,
        filter: impl 'a + Fn(&DiffHunkSummary) -> bool,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let mut cursor = hunks.filter::<_, DiffHunkSummary>(buffer, filter);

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

struct ResolvedDiffOptions {
    word_diff_options: Option<DiffOptions>,
    whitespace_diff_mode: WhitespaceDiffMode,
    language_scope: Option<language::LanguageScope>,
}

impl ResolvedDiffOptions {
    fn with_whitespace_diff_mode(&self, whitespace_diff_mode: WhitespaceDiffMode) -> Self {
        Self {
            word_diff_options: self.word_diff_options.as_ref().map(|options| DiffOptions {
                language_scope: options.language_scope.clone(),
                whitespace_diff_mode,
                ..*options
            }),
            whitespace_diff_mode,
            language_scope: self.language_scope.clone(),
        }
    }
}

type SnapshotSettings = (WhitespaceDiffMode, bool, Option<LanguageName>);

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
                word_diff_options: Some(DiffOptions {
                    language_scope: language_scope.clone(),
                    max_word_diff_line_count: MAX_WORD_DIFF_LINE_COUNT,
                    whitespace_diff_mode: WhitespaceDiffMode::None,
                    ..Default::default()
                }),
                whitespace_diff_mode: WhitespaceDiffMode::None,
                language_scope,
            };
        }
    }

    let settings = LanguageSettings::resolve_for_file(file, language.as_ref(), cx);
    let whitespace_diff_mode = settings.whitespace_diff_mode;
    let word_diff_options = settings.word_diff_enabled.then(|| DiffOptions {
        language_scope: language_scope.clone(),
        max_word_diff_line_count: MAX_WORD_DIFF_LINE_COUNT,
        whitespace_diff_mode,
        ..Default::default()
    });
    ResolvedDiffOptions {
        word_diff_options,
        whitespace_diff_mode,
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

fn build_internal_hunk(
    diff_base_byte_range: Range<usize>,
    base_line_count: usize,
    buffer_row_range: Range<u32>,
    diff_base_rope: &Rope,
    buffer: &text::BufferSnapshot,
    diff_options: Option<&DiffOptions>,
    allow_unequal_line_count_word_diff: bool,
) -> InternalDiffHunk {
    let start = Point::new(buffer_row_range.start, 0);
    let end = Point::new(buffer_row_range.end, 0);
    let buffer_range = buffer.anchor_before(start)..buffer.anchor_before(end);
    let buffer_line_count = buffer_row_range.len();

    let (base_word_diffs, buffer_word_diffs) = if let Some(diff_options) = diff_options
        && !buffer_row_range.is_empty()
        && base_line_count > 0
        && diff_options.max_word_diff_line_count >= base_line_count
        && diff_options.max_word_diff_line_count >= buffer_line_count
        && (allow_unequal_line_count_word_diff || base_line_count == buffer_line_count)
    {
        let base_text: String = diff_base_rope
            .chunks_in_range(diff_base_byte_range.clone())
            .collect();
        let buffer_text: String = buffer.text_for_range(buffer_range.clone()).collect();

        let (base_word_diffs, buffer_word_diffs_relative) = word_diff_ranges(
            &base_text,
            &buffer_text,
            DiffOptions {
                language_scope: diff_options.language_scope.clone(),
                ..*diff_options
            },
        );

        let buffer_start_offset = buffer_range.start.to_offset(buffer);
        let buffer_word_diffs = buffer_word_diffs_relative
            .into_iter()
            .map(|range| {
                let start = buffer.anchor_after(buffer_start_offset + range.start);
                let end = buffer.anchor_after(buffer_start_offset + range.end);
                start..end
            })
            .collect();

        (base_word_diffs, buffer_word_diffs)
    } else {
        (Vec::default(), Vec::default())
    };

    InternalDiffHunk {
        buffer_range,
        diff_base_byte_range: diff_base_byte_range.clone(),
        diff_base_point_range: diff_base_rope.offset_to_point(diff_base_byte_range.start)
            ..diff_base_rope.offset_to_point(diff_base_byte_range.end),
        base_word_diffs,
        buffer_word_diffs,
    }
}

struct HunkSink<'a> {
    diff_base_rope: &'a Rope,
    buffer: &'a text::BufferSnapshot,
    diff_options: Option<&'a DiffOptions>,
    old_line_offsets: Vec<usize>,
    hunks: Vec<InternalDiffHunk>,
}

impl<'a> HunkSink<'a> {
    fn new(
        diff_base: &'a str,
        diff_base_rope: &'a Rope,
        buffer: &'a text::BufferSnapshot,
        diff_options: Option<&'a DiffOptions>,
    ) -> Self {
        let old_line_offsets = Self::compute_line_offsets(diff_base);
        Self {
            diff_base_rope,
            buffer,
            diff_options,
            old_line_offsets,
            hunks: Vec::new(),
        }
    }

    fn compute_line_offsets(text: &str) -> Vec<usize> {
        let mut offsets = vec![0];
        let mut offset = 0;
        for line in lines(text) {
            offset += line.len();
            offsets.push(offset);
        }
        offsets
    }
}

impl HunkSink<'_> {
    fn process_change(&mut self, before: Range<u32>, after: Range<u32>) {
        let old_start = before.start as usize;
        let old_end = before.end as usize;
        let new_start = after.start as usize;
        let new_end = after.end as usize;

        let diff_base_byte_range = self.old_line_offsets[old_start]..self.old_line_offsets[old_end];
        let buffer_row_range = (new_start as u32)..(new_end as u32);
        let base_line_count = old_end - old_start;

        self.hunks.push(build_internal_hunk(
            diff_base_byte_range,
            base_line_count,
            buffer_row_range,
            self.diff_base_rope,
            self.buffer,
            self.diff_options,
            false,
        ));
    }

    fn finish(self) -> Vec<InternalDiffHunk> {
        self.hunks
    }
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
            viewer_overrides: HashMap::default(),
            recalculate_override_task: Task::ready(()),
            owns_overrides: false,
            settings_language: None,
            diff_changed_events: 0,
            secondary_events_heard: 0,
            secondary_event_reported: None,
            _secondary_subscription: None,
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
            viewer_overrides: HashMap::default(),
            recalculate_override_task: Task::ready(()),
            owns_overrides: false,
            settings_language: None,
            diff_changed_events: 0,
            secondary_events_heard: 0,
            secondary_event_reported: None,
            _secondary_subscription: None,
        }
    }

    pub fn set_file(&mut self, file: Option<Arc<dyn language::File>>) {
        self.file = file;
    }

    /// The language whose settings apply when the base text has none, as for
    /// an index text buffer that is not highlighted. Keeps a diff and its
    /// secondary resolving the same whitespace mode.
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
            whitespace_diff_mode: WhitespaceDiffMode::None,
            word_diff_enabled: true,
            language: base_text_snapshot
                .language()
                .map(|language| language.name()),
            whitespace_hunks: None,
            alignment_hunks: None,
            override_diffs: Vec::new(),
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
            viewer_overrides: HashMap::default(),
            recalculate_override_task: Task::ready(()),
            owns_overrides: false,
            settings_language: None,
            diff_changed_events: 0,
            secondary_events_heard: 0,
            secondary_event_reported: None,
            _secondary_subscription: None,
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
        self.secondary_events_heard = diff.read(cx).diff_changed_events;
        self.secondary_event_reported = None;
        self._secondary_subscription = Some(cx.subscribe(&diff, |this, _, event, cx| {
            let BufferDiffEvent::DiffChanged(DiffChanged { changed_range, .. }) = event else {
                return;
            };
            // Events arrive in emission order, so this count is the event's
            // number among the secondary diff's events.
            this.secondary_events_heard += 1;
            if this.secondary_event_reported == Some(this.secondary_events_heard) {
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
                    .hunks_intersecting_range_for_whitespace_filter(
                        full_range.clone(),
                        buffer,
                        WhitespaceDiffFilter::Override(mode),
                    )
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
                    .raw_hunks_intersecting_range_for_whitespace_filter(
                        full_range.clone(),
                        buffer,
                        WhitespaceDiffFilter::Override(mode),
                    )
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
        // With no HEAD, the whole file is one staged addition; unstaging it
        // removes the file from the index entirely.
        if !diff_snapshot.base_text_exists {
            return None;
        }
        let head_text = diff_snapshot.base_text.as_rope();
        let mut edits = hunks
            .iter()
            .map(|hunk| {
                let index_range = hunk.buffer_range.to_offset(index_buffer);
                let replacement_text: Arc<str> = Arc::from(
                    head_text
                        .chunks_in_range(hunk.diff_base_byte_range.clone())
                        .collect::<String>(),
                );
                (index_range, replacement_text)
            })
            .collect::<Vec<_>>();
        edits.sort_by_key(|(range, _)| range.start);
        Some(edits)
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
        let raw_word_diff_options =
            diff_options
                .word_diff_options
                .as_ref()
                .map(|options| DiffOptions {
                    language_scope: options.language_scope.clone(),
                    whitespace_diff_mode: WhitespaceDiffMode::None,
                    ..*options
                });
        let whitespace_diff_mode = diff_options.whitespace_diff_mode;
        let word_diff_enabled = diff_options.word_diff_options.is_some();
        let language = language.map(|language| language.name());
        let override_modes = self.requested_override_modes(whitespace_diff_mode);
        let buffer_snapshot = buffer.clone();
        let base_text_snapshot = base_text_snapshot.clone();
        let base_text_exists = base_text.is_some();
        let (unchanged_hunks, unchanged_whitespace, unchanged_overrides) = self
            .diff_snapshot
            .as_ref()
            .and_then(|diff_snapshot| {
                if diff_snapshot.base_text_exists == base_text_exists
                    && diff_snapshot.base_text.version() == base_text_snapshot.version()
                    && diff_snapshot.buffer_snapshot.version() == buffer_snapshot.version()
                    && diff_snapshot.word_diff_enabled == word_diff_enabled
                    && diff_snapshot.language == language
                {
                    let unchanged_whitespace =
                        (diff_snapshot.whitespace_diff_mode == whitespace_diff_mode).then(|| {
                            (
                                diff_snapshot.whitespace_hunks.clone(),
                                diff_snapshot.alignment_hunks.clone(),
                            )
                        });
                    Some((
                        Some(diff_snapshot.hunks.clone()),
                        unchanged_whitespace,
                        diff_snapshot.override_diffs.clone(),
                    ))
                } else {
                    None
                }
            })
            .unwrap_or((None, None, Vec::new()));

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

            let (whitespace_hunks, alignment_hunks) =
                if let Some((cached_whitespace, cached_alignment)) = unchanged_whitespace {
                    (cached_whitespace, cached_alignment)
                } else if whitespace_diff_mode == WhitespaceDiffMode::None {
                    (None, None)
                } else if !base_text_exists {
                    (Some(hunks.clone()), Some(hunks.clone()))
                } else if hunks.is_empty() {
                    (Some(SumTree::new(&buffer)), Some(SumTree::new(&buffer)))
                } else if let Some(base_text) = base_text.as_ref() {
                    let (whitespace, alignment) = compute_whitespace_and_alignment_hunks(
                        base_text,
                        base_text_snapshot.as_rope(),
                        &buffer,
                        &diff_options,
                    );
                    (Some(whitespace), Some(alignment))
                } else {
                    (None, None)
                };

            let override_diffs = override_modes
                .into_iter()
                .filter_map(|mode| {
                    if let Some(cached) =
                        unchanged_overrides.iter().find(|entry| entry.mode == mode)
                    {
                        return Some(cached.clone());
                    }
                    let (whitespace_hunks, alignment_hunks) = if !base_text_exists {
                        (hunks.clone(), hunks.clone())
                    } else if hunks.is_empty() {
                        (SumTree::new(&buffer), SumTree::new(&buffer))
                    } else {
                        let base_text = base_text.as_ref()?;
                        compute_whitespace_and_alignment_hunks(
                            base_text,
                            base_text_snapshot.as_rope(),
                            &buffer,
                            &diff_options.with_whitespace_diff_mode(mode),
                        )
                    };
                    Some(WhitespaceModeDiff {
                        mode,
                        whitespace_hunks,
                        alignment_hunks,
                    })
                })
                .collect();

            BufferDiffUpdate {
                hunks,
                whitespace_diff_mode,
                word_diff_enabled,
                language,
                whitespace_hunks,
                alignment_hunks,
                override_diffs,
                base_text: base_text_snapshot,
                base_text_exists,
                buffer_snapshot,
            }
        })
    }

    /// Forces `mode` for the viewer, taking precedence over per-file and
    /// per-language settings. `None` drops the viewer's override.
    pub fn set_viewer_whitespace_override(
        &mut self,
        viewer: AnyWeakEntity,
        mode: Option<WhitespaceDiffMode>,
        cx: &mut Context<Self>,
    ) {
        if let Some(secondary_diff) = self.secondary_diff.clone() {
            secondary_diff.update(cx, |secondary_diff, _| {
                secondary_diff.store_viewer_override(viewer.clone(), mode);
            });
        }
        let previous_viewer_mode = self.store_viewer_override(viewer, mode);
        self.owns_overrides |= mode.is_some() || previous_viewer_mode.is_some();
        if previous_viewer_mode != mode {
            // The viewer's visible hunks change wholesale, which no hunk
            // comparison between snapshots reports.
            let full_range = text::Anchor::min_max_range_for_buffer(self.buffer_id);
            let base_text_len = self.base_text_buffer.read(cx).len();
            self.emit_diff_changed(
                DiffChanged {
                    changed_range: Some(full_range.clone()),
                    base_text_changed_range: Some(0..base_text_len),
                    extended_range: Some(full_range),
                    base_text_changed: false,
                },
                cx,
            );
        }
        self.reconcile_whitespace_overrides(cx);
    }

    fn store_viewer_override(
        &mut self,
        viewer: AnyWeakEntity,
        mode: Option<WhitespaceDiffMode>,
    ) -> Option<WhitespaceDiffMode> {
        self.viewer_overrides
            .retain(|_, (viewer, _)| viewer.upgrade().is_some());
        let previous = self
            .viewer_overrides
            .get(&viewer.entity_id())
            .map(|(_, mode)| *mode);
        match mode {
            Some(mode) => {
                self.viewer_overrides
                    .insert(viewer.entity_id(), (viewer, mode));
            }
            None => {
                self.viewer_overrides.remove(&viewer.entity_id());
            }
        }
        previous
    }

    fn snapshot_has_requested_overrides(&self) -> bool {
        let Some(snapshot) = self.diff_snapshot.as_ref() else {
            return true;
        };
        let requested = self.requested_override_modes(snapshot.whitespace_diff_mode);
        requested
            .iter()
            .all(|mode| snapshot.has_whitespace_diff_mode(*mode))
            && snapshot
                .override_diffs
                .iter()
                .all(|entry| requested.contains(&entry.mode))
    }

    /// The settings a snapshot was computed under, which a settings-driven
    /// recalculation changes without changing any text version.
    fn snapshot_settings(&self) -> Option<SnapshotSettings> {
        self.diff_snapshot.as_ref().map(|snapshot| {
            (
                snapshot.whitespace_diff_mode,
                snapshot.word_diff_enabled,
                snapshot.language.clone(),
            )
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

    /// Recalculates until the snapshot holds a diff for every mode a viewer
    /// requested, so an override survives recalculations that were already
    /// in flight when it was set. Called after every applied snapshot and
    /// whenever an override update is discarded as outdated.
    ///
    /// The secondary diff is recalculated with this one and applied first,
    /// so listeners never see the two diffs in different modes.
    fn reconcile_whitespace_overrides(&mut self, cx: &mut Context<Self>) {
        if !self.owns_overrides || self.diff_snapshot.is_none() {
            return;
        }
        let secondary_diff = self
            .secondary_diff
            .clone()
            .filter(|secondary| secondary.read(cx).diff_snapshot.is_some());
        let secondary_satisfied = secondary_diff
            .as_ref()
            .is_none_or(|secondary| secondary.read(cx).snapshot_has_requested_overrides());
        if secondary_satisfied && self.snapshot_has_requested_overrides() {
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
        self.recalculate_override_task = cx.spawn(async move |this, cx| {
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
                    this.reconcile_whitespace_overrides(cx);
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

    fn requested_override_modes(
        &self,
        settings_mode: WhitespaceDiffMode,
    ) -> Vec<WhitespaceDiffMode> {
        let mut modes = Vec::new();
        for (viewer, mode) in self.viewer_overrides.values() {
            if viewer.upgrade().is_some()
                && *mode != WhitespaceDiffMode::None
                && *mode != settings_mode
                && !modes.contains(mode)
            {
                modes.push(*mode);
            }
        }
        modes
    }

    /// `secondary_diff_change` is the range the secondary diff's latest
    /// `set_snapshot_with_secondary` returned, when both diffs are updated
    /// together. This diff reports that change in its own `DiffChanged`, and
    /// its subscription to the secondary diff then skips that event, so
    /// listeners redo their work once per update rather than twice.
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
            whitespace_diff_mode: new_whitespace_diff_mode,
            word_diff_enabled: new_word_diff_enabled,
            language: new_language,
            whitespace_hunks: new_whitespace_hunks,
            alignment_hunks: new_alignment_hunks,
            override_diffs: new_override_diffs,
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
                whitespace_diff_mode: WhitespaceDiffMode::None,
                word_diff_enabled: true,
                language: None,
                whitespace_hunks: None,
                alignment_hunks: None,
                override_diffs: Vec::new(),
                pending_hunks: SumTree::new(buffer),
                base_text: new_base_text.clone(),
                base_text_exists: false,
                buffer_snapshot: new_buffer_snapshot.clone(),
                secondary_diff: None,
            });
        let mut new_snapshot = BufferDiffSnapshot {
            hunks: new_hunks.clone(),
            whitespace_diff_mode: new_whitespace_diff_mode,
            word_diff_enabled: new_word_diff_enabled,
            language: new_language,
            whitespace_hunks: new_whitespace_hunks,
            alignment_hunks: new_alignment_hunks,
            override_diffs: new_override_diffs,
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
                let mut non_raw_modes = old_snapshot.active_non_raw_modes();
                for mode in new_snapshot.active_non_raw_modes() {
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
                        && old_snapshot.whitespace_diff_mode != WhitespaceDiffMode::None
                        && old_snapshot.has_whitespace_diff_mode(old_snapshot.whitespace_diff_mode)
                    {
                        let cross_mode_changed = compare_hunks(
                            new_snapshot.active_hunks_for_mode(mode),
                            old_snapshot.active_hunks_for_mode(old_snapshot.whitespace_diff_mode),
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
            self.secondary_event_reported = self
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
        self.reconcile_whitespace_overrides(cx);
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
        self.changed_row_counts_for_whitespace_filter(WhitespaceDiffFilter::Disabled)
    }

    pub fn changed_row_counts_for_whitespace_filter(
        &self,
        filter: WhitespaceDiffFilter,
    ) -> (u32, u32) {
        self.diff_snapshot.as_ref().map_or((0, 0), |diff_snapshot| {
            diff_snapshot.changed_row_counts_for_whitespace_filter(filter)
        })
    }

    pub fn snapshot(&self, cx: &App) -> BufferDiffSnapshot {
        let mut snapshot = self.diff_snapshot.clone().unwrap_or_else(|| {
            let base_text = self.base_text_buffer.read(cx).snapshot();
            BufferDiffSnapshot {
                hunks: SumTree::new(&self.buffer_snapshot),
                whitespace_diff_mode: WhitespaceDiffMode::None,
                word_diff_enabled: true,
                language: None,
                whitespace_hunks: None,
                alignment_hunks: None,
                override_diffs: Vec::new(),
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

impl DiffHunk {
    pub fn is_created_file(&self) -> bool {
        self.diff_base_byte_range == (0..0)
            && self.buffer_range.start.is_min()
            && self.buffer_range.end.is_max()
    }

    pub fn status(&self) -> DiffHunkStatus {
        let kind = if self.buffer_range.start == self.buffer_range.end {
            DiffHunkStatusKind::Deleted
        } else if self.diff_base_byte_range.is_empty() {
            DiffHunkStatusKind::Added
        } else {
            DiffHunkStatusKind::Modified
        };
        DiffHunkStatus {
            kind,
            secondary: self.secondary_status,
        }
    }
}

impl DiffHunkStatus {
    pub fn has_secondary_hunk(&self) -> bool {
        matches!(
            self.secondary,
            DiffHunkSecondaryStatus::HasSecondaryHunk
                | DiffHunkSecondaryStatus::SecondaryHunkAdditionPending
                | DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk
        )
    }

    pub fn is_pending(&self) -> bool {
        matches!(
            self.secondary,
            DiffHunkSecondaryStatus::SecondaryHunkAdditionPending
                | DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
        )
    }

    pub fn is_deleted(&self) -> bool {
        self.kind == DiffHunkStatusKind::Deleted
    }

    pub fn is_modified(&self) -> bool {
        self.kind == DiffHunkStatusKind::Modified
    }

    pub fn added(secondary: DiffHunkSecondaryStatus) -> Self {
        Self {
            kind: DiffHunkStatusKind::Added,
            secondary,
        }
    }

    pub fn modified(secondary: DiffHunkSecondaryStatus) -> Self {
        Self {
            kind: DiffHunkStatusKind::Modified,
            secondary,
        }
    }

    pub fn deleted(secondary: DiffHunkSecondaryStatus) -> Self {
        Self {
            kind: DiffHunkStatusKind::Deleted,
            secondary,
        }
    }

    pub fn deleted_none() -> Self {
        Self {
            kind: DiffHunkStatusKind::Deleted,
            secondary: DiffHunkSecondaryStatus::NoSecondaryHunk,
        }
    }

    pub fn added_none() -> Self {
        Self {
            kind: DiffHunkStatusKind::Added,
            secondary: DiffHunkSecondaryStatus::NoSecondaryHunk,
        }
    }

    pub fn modified_none() -> Self {
        Self {
            kind: DiffHunkStatusKind::Modified,
            secondary: DiffHunkSecondaryStatus::NoSecondaryHunk,
        }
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

#[cfg(test)]
mod tests {
    use std::{fmt::Write as _, sync::mpsc};

    use super::*;
    use gpui::TestAppContext;
    use pretty_assertions::{assert_eq, assert_ne};
    use rand::{Rng as _, rngs::StdRng};
    use text::{Buffer, BufferId, ReplicaId, Rope};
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

            let optimized_patch = diff.patch_for_buffer_range_for_whitespace_filter(
                range.clone(),
                &buffer_snapshot,
                WhitespaceDiffFilter::FollowSettings,
            );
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

            let optimized_patch = diff.patch_for_base_text_range_for_whitespace_filter(
                range.clone(),
                &buffer_snapshot,
                WhitespaceDiffFilter::FollowSettings,
            );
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
        snapshot.buffer_point_to_base_text_range_for_whitespace_filter(
            Point::new(0, 0),
            &buffer_snapshot,
            WhitespaceDiffFilter::FollowSettings,
        );
        snapshot.buffer_point_to_base_text_range_for_whitespace_filter(
            Point::new(1, 0),
            &buffer_snapshot,
            WhitespaceDiffFilter::FollowSettings,
        );
    }
}
