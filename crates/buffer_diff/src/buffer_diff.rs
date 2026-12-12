use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Task};
use imara_diff::{Algorithm, Diff, IndentHeuristic, IndentLevel, InternedInput, sources::lines};
use language::{
    Capability, DiffOptions, HORIZONTAL_WHITESPACE, Language, LanguageName, LanguageRegistry,
    is_horizontal_whitespace, language_settings::LanguageSettings, non_whitespace_tokens,
    tokenize_with_newlines, word_diff_ranges,
};
pub use language::language_settings::WhitespaceDiffMode;
use rope::Rope;
use std::{
    cmp::Ordering,
    collections::HashSet,
    iter,
    ops::{Range, RangeInclusive},
    sync::Arc,
};
use sum_tree::SumTree;
use text::{
    Anchor, Bias, BufferId, Edit, OffsetRangeExt, Patch, Point, ToOffset as _, ToPoint as _,
};
use util::{ResultExt, debug_panic};

pub const MAX_WORD_DIFF_LINE_COUNT: usize = 5;

pub struct BufferDiff {
    pub buffer_id: BufferId,
    base_text_buffer: Entity<language::Buffer>,
    file: Option<Arc<dyn language::File>>,
    diff_snapshot: Option<BufferDiffSnapshot>,
    secondary_diff: Option<Entity<BufferDiff>>,
    buffer_snapshot: text::BufferSnapshot,
    operations: Option<Arc<dyn DiffOperations>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunkSelection {
    pub buffer_range: Range<Anchor>,
    pub diff_base_byte_range: Range<usize>,
    pub use_whitespace_diff_mode: bool,
}

pub trait DiffOperations {
    fn supports_staging(&self) -> bool;
    fn supports_unstaging(&self) -> bool;
    fn supports_restore(&self) -> bool;
    fn stage(
        &self,
        _diff: Entity<BufferDiff>,
        _buffer: Option<Entity<language::Buffer>>,
        _hunks: Vec<DiffHunkSelection>,
        _cx: &mut App,
    ) {
    }
    fn unstage(
        &self,
        _diff: Entity<BufferDiff>,
        _buffer: Option<Entity<language::Buffer>>,
        _hunks: Vec<DiffHunkSelection>,
        _cx: &mut App,
    ) {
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
    whitespace_hunks: Option<SumTree<InternalDiffHunk>>,
    alignment_hunks: Option<SumTree<InternalDiffHunk>>,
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
    whitespace_hunks: Option<SumTree<InternalDiffHunk>>,
    alignment_hunks: Option<SumTree<InternalDiffHunk>>,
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

    fn active_hunks(&self, use_whitespace_diff_mode: bool) -> &SumTree<InternalDiffHunk> {
        if use_whitespace_diff_mode {
            self.whitespace_hunks.as_ref().unwrap_or(&self.hunks)
        } else {
            &self.hunks
        }
    }

    fn active_alignment_hunks(&self, use_whitespace_diff_mode: bool) -> &SumTree<InternalDiffHunk> {
        if use_whitespace_diff_mode {
            self.alignment_hunks
                .as_ref()
                .or(self.whitespace_hunks.as_ref())
                .unwrap_or(&self.hunks)
        } else {
            &self.hunks
        }
    }

    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty()
    }

    pub fn is_empty_for_whitespace(&self, use_whitespace_diff_mode: bool) -> bool {
        self.active_hunks(use_whitespace_diff_mode).is_empty()
    }

    pub fn changed_row_counts(&self) -> (u32, u32) {
        self.changed_row_counts_for_whitespace(false)
    }

    pub fn changed_row_counts_for_whitespace(&self, use_whitespace_diff_mode: bool) -> (u32, u32) {
        let summary = self.active_hunks(use_whitespace_diff_mode).summary();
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
        self.hunks_intersecting_range_for_whitespace(range, buffer, false)
    }

    pub fn hunks_intersecting_range_for_whitespace<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
        use_whitespace_diff_mode: bool,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let unstaged_counterpart = self.secondary_diff.as_deref();
        let range = range.to_offset(buffer);
        let filter = move |summary: &DiffHunkSummary| {
            let summary_range = summary.buffer_range.to_offset(buffer);
            let before_start = summary_range.end < range.start;
            let after_end = summary_range.start > range.end;
            !before_start && !after_end
        };
        self.hunks_intersecting_range_impl(
            self.active_hunks(use_whitespace_diff_mode),
            use_whitespace_diff_mode,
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
        self.raw_hunks_intersecting_range_for_whitespace(range, buffer, false)
    }

    pub fn raw_hunks_intersecting_range_for_whitespace<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
        use_whitespace_diff_mode: bool,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let range = range.to_offset(buffer);
        let filter = move |summary: &DiffHunkSummary| {
            let summary_range = summary.buffer_range.to_offset(buffer);
            !(summary_range.end < range.start) && !(summary_range.start > range.end)
        };
        self.active_hunks(use_whitespace_diff_mode)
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
        self.base_text_range_for_buffer_range_for_whitespace(range, buffer, false)
    }

    pub fn base_text_range_for_buffer_range_for_whitespace(
        &self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
        use_whitespace_diff_mode: bool,
    ) -> Range<usize> {
        if !use_whitespace_diff_mode || self.whitespace_diff_mode == WhitespaceDiffMode::None {
            let point_range = range.to_point(buffer);
            let patch =
                self.patch_for_buffer_range_impl(point_range.start..=point_range.end, buffer, false);
            let start_point = patch.edit_for_old_position(point_range.start).new.start;
            let end_point = patch.edit_for_old_position(point_range.end).new.end;
            let base_text = self.base_text();
            let start = base_text.point_to_offset(start_point.min(base_text.max_point()));
            let end = base_text.point_to_offset(end_point.min(base_text.max_point()));
            return start.min(end)..end;
        }

        if !self.base_text_exists {
            return 0..0;
        }

        let requested_range = range.to_point(buffer);
        let mut expanded_range = requested_range.clone();
        let mut zero_width_base_range: Option<Range<usize>> = None;

        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.buffer_range.end.cmp(&range.start, buffer).is_lt();
            let after_end = summary.buffer_range.start.cmp(&range.end, buffer).is_gt();
            !before_start && !after_end
        };

        for hunk in self
            .active_hunks(true)
            .filter::<_, DiffHunkSummary>(buffer, filter)
        {
            let hunk_point_range = hunk.buffer_range.to_point(buffer);
            let overlaps = if requested_range.is_empty() && hunk_point_range.is_empty() {
                hunk_point_range.start == requested_range.start
            } else if requested_range.is_empty() {
                hunk_point_range.start < requested_range.start
                    && requested_range.start < hunk_point_range.end
            } else if hunk_point_range.is_empty() {
                requested_range.start < hunk_point_range.start
                    && hunk_point_range.start < requested_range.end
            } else {
                hunk_point_range.start < requested_range.end
                    && hunk_point_range.end > requested_range.start
            };
            if overlaps {
                expanded_range.start = expanded_range.start.min(hunk_point_range.start);
                expanded_range.end = expanded_range.end.max(hunk_point_range.end);
                if hunk_point_range.is_empty() {
                    if let Some(base_range) = zero_width_base_range.as_mut() {
                        base_range.start = base_range.start.min(hunk.diff_base_byte_range.start);
                        base_range.end = base_range.end.max(hunk.diff_base_byte_range.end);
                    } else {
                        zero_width_base_range = Some(hunk.diff_base_byte_range.clone());
                    }
                }
            }
        }

        if expanded_range.is_empty()
            && let Some(base_range) = zero_width_base_range
        {
            return base_range;
        }

        let original_snapshot = self.original_buffer_snapshot();
        let mut edits_since_diff = Patch::new(
            buffer
                .edits_since::<Point>(&self.buffer_snapshot.version)
                .collect::<Vec<_>>(),
        );
        edits_since_diff.invert();

        let original_start = {
            let edit = edits_since_diff.edit_for_old_position(expanded_range.start);
            if expanded_range.start == edit.old.end && edit.old.start < edit.old.end {
                edit.new.end
            } else {
                edit.new.start
            }
        };
        let original_end = {
            let edit = edits_since_diff.edit_for_old_position(expanded_range.end);
            if expanded_range.end == edit.old.start
                && (edit.old.end > edit.old.start || expanded_range.start < expanded_range.end)
            {
                edit.new.start
            } else {
                edit.new.end
            }
        }
        .max(original_start);

        let alignment_hunks = self.active_alignment_hunks(true);
        let original_is_empty = original_start == original_end;

        let start_point = {
            let mut cursor = alignment_hunks.cursor::<DiffHunkSummary>(original_snapshot);
            cursor.seek(
                &original_snapshot.anchor_before(original_start),
                Bias::Left,
            );
            let (mut last_buffer_range, mut last_base) = cursor
                .prev_item()
                .map(|previous| {
                    (
                        previous.buffer_range.end.to_point(original_snapshot),
                        previous.diff_base_point_range.end,
                    )
                })
                .unwrap_or((Point::zero(), Point::zero()));
            loop {
                let Some(hunk) = cursor.item() else {
                    break last_base + (original_start - last_buffer_range);
                };
                let hunk_buffer_range = hunk.buffer_range.to_point(original_snapshot);
                if hunk_buffer_range.end < original_start
                    || (hunk_buffer_range.end == original_start
                        && (hunk_buffer_range.start < hunk_buffer_range.end || !original_is_empty))
                {
                    last_buffer_range = hunk_buffer_range.end;
                    last_base = hunk.diff_base_point_range.end;
                    cursor.next();
                    continue;
                }
                if original_start < hunk_buffer_range.start {
                    break last_base + (original_start - last_buffer_range);
                } else {
                    break hunk.diff_base_point_range.start;
                }
            }
        };

        let end_point = {
            let mut cursor = alignment_hunks.cursor::<DiffHunkSummary>(original_snapshot);
            cursor.seek(&original_snapshot.anchor_before(original_end), Bias::Left);
            let (last_buffer_range, last_base) = cursor
                .prev_item()
                .map(|previous| {
                    (
                        previous.buffer_range.end.to_point(original_snapshot),
                        previous.diff_base_point_range.end,
                    )
                })
                .unwrap_or((Point::zero(), Point::zero()));
            if let Some(hunk) = cursor.item() {
                let hunk_buffer_range = hunk.buffer_range.to_point(original_snapshot);
                if original_end < hunk_buffer_range.start
                    || (original_end == hunk_buffer_range.start
                        && (hunk_buffer_range.start < hunk_buffer_range.end || !original_is_empty))
                {
                    last_base + (original_end - last_buffer_range)
                } else {
                    hunk.diff_base_point_range.end
                }
            } else {
                last_base + (original_end - last_buffer_range)
            }
        };

        let base_text = self.base_text();
        let end = base_text.point_to_offset(end_point.min(base_text.max_point()));
        if original_is_empty && zero_width_base_range.is_none() {
            return end..end;
        }
        let start = base_text.point_to_offset(start_point.min(base_text.max_point()));
        start.min(end)..end
    }

    pub fn hunks_intersecting_range_rev<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_intersecting_range_rev_for_whitespace(range, buffer, false)
    }

    pub fn hunks_intersecting_range_rev_for_whitespace<'a>(
        &'a self,
        range: Range<Anchor>,
        buffer: &'a text::BufferSnapshot,
        use_whitespace_diff_mode: bool,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.buffer_range.end.cmp(&range.start, buffer).is_lt();
            let after_end = summary.buffer_range.start.cmp(&range.end, buffer).is_gt();
            !before_start && !after_end
        };
        self.hunks_intersecting_range_rev_impl(
            self.active_hunks(use_whitespace_diff_mode),
            filter,
            buffer,
        )
    }

    pub fn hunks_intersecting_base_text_range<'a>(
        &'a self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_intersecting_base_text_range_for_whitespace(range, main_buffer, false)
    }

    pub fn hunks_intersecting_base_text_range_for_whitespace<'a>(
        &'a self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
        use_whitespace_diff_mode: bool,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let unstaged_counterpart = self.secondary_diff.as_deref();
        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.diff_base_byte_range.end < range.start;
            let after_end = summary.diff_base_byte_range.start > range.end;
            !before_start && !after_end
        };
        self.hunks_intersecting_range_impl(
            self.active_hunks(use_whitespace_diff_mode),
            use_whitespace_diff_mode,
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
        self.hunks_intersecting_base_text_range_rev_for_whitespace(range, main_buffer, false)
    }

    pub fn hunks_intersecting_base_text_range_rev_for_whitespace<'a>(
        &'a self,
        range: Range<usize>,
        main_buffer: &'a text::BufferSnapshot,
        use_whitespace_diff_mode: bool,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let filter = move |summary: &DiffHunkSummary| {
            let before_start = summary.diff_base_byte_range.end.cmp(&range.start).is_lt();
            let after_end = summary.diff_base_byte_range.start.cmp(&range.end).is_gt();
            !before_start && !after_end
        };
        self.hunks_intersecting_range_rev_impl(
            self.active_hunks(use_whitespace_diff_mode),
            filter,
            main_buffer,
        )
    }

    pub fn hunks<'a>(
        &'a self,
        buffer_snapshot: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_for_whitespace(buffer_snapshot, false)
    }

    pub fn hunks_for_whitespace<'a>(
        &'a self,
        buffer_snapshot: &'a text::BufferSnapshot,
        use_whitespace_diff_mode: bool,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_intersecting_range_for_whitespace(
            Anchor::min_max_range_for_buffer(buffer_snapshot.remote_id()),
            buffer_snapshot,
            use_whitespace_diff_mode,
        )
    }

    pub fn hunks_in_row_range<'a>(
        &'a self,
        range: Range<u32>,
        buffer: &'a text::BufferSnapshot,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        self.hunks_in_row_range_for_whitespace(range, buffer, false)
    }

    pub fn hunks_in_row_range_for_whitespace<'a>(
        &'a self,
        range: Range<u32>,
        buffer: &'a text::BufferSnapshot,
        use_whitespace_diff_mode: bool,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let start = buffer.anchor_before(Point::new(range.start, 0));
        let end = buffer.anchor_after(Point::new(range.end, 0));
        self.hunks_intersecting_range_for_whitespace(start..end, buffer, use_whitespace_diff_mode)
    }

    pub fn range_to_hunk_range(
        &self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
    ) -> (Option<Range<Anchor>>, Option<Range<usize>>) {
        self.range_to_hunk_range_for_whitespace(range, buffer, false)
    }

    pub fn range_to_hunk_range_for_whitespace(
        &self,
        range: Range<Anchor>,
        buffer: &text::BufferSnapshot,
        use_whitespace_diff_mode: bool,
    ) -> (Option<Range<Anchor>>, Option<Range<usize>>) {
        let first_hunk = self
            .hunks_intersecting_range_for_whitespace(
                range.clone(),
                buffer,
                use_whitespace_diff_mode,
            )
            .next();
        let last_hunk = self
            .hunks_intersecting_range_rev_for_whitespace(range, buffer, use_whitespace_diff_mode)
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

    /// Returns a patch mapping the provided main buffer snapshot to the base text of this diff.
    ///
    /// The returned patch is guaranteed to be accurate for all main buffer points in the provided range,
    /// but not necessarily for points outside that range.
    pub fn patch_for_buffer_range<'a>(
        &'a self,
        range: RangeInclusive<Point>,
        buffer: &'a text::BufferSnapshot,
    ) -> Patch<Point> {
        self.patch_for_buffer_range_impl(range, buffer, true)
    }

    fn patch_for_buffer_range_impl<'a>(
        &'a self,
        range: RangeInclusive<Point>,
        buffer: &'a text::BufferSnapshot,
        use_alignment_hunks: bool,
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
        let hunks = self.active_alignment_hunks(use_alignment_hunks);
        let separate_touching = use_alignment_hunks
            && self.whitespace_diff_mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;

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
        for hunk in self.active_alignment_hunks(true).iter() {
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

    /// Returns a patch mapping the base text of this diff to the provided main buffer snapshot.
    ///
    /// The returned patch is guaranteed to be accurate for all base text points in the provided range,
    /// but not necessarily for points outside that range.
    pub fn patch_for_base_text_range<'a>(
        &'a self,
        range: RangeInclusive<Point>,
        buffer: &'a text::BufferSnapshot,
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
        let separate_touching =
            self.whitespace_diff_mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;
        let mut hunk_patch = Vec::new();
        let mut last_can_trim_end = false;
        let hunks = self.active_alignment_hunks(true);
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
                |hunk| {
                    hunk.buffer_range.start.to_point(original_snapshot) >= first_edit.old.start
                },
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
        for hunk in self.active_alignment_hunks(true).iter() {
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

    pub fn buffer_point_to_base_text_range(
        &self,
        point: Point,
        buffer: &text::BufferSnapshot,
    ) -> Range<Point> {
        let patch = self.patch_for_buffer_range(point..=point, buffer);
        let edit = patch.edit_for_old_position(point);
        edit.new
    }

    pub fn buffer_point_to_base_text_point(
        &self,
        point: Point,
        buffer: &text::BufferSnapshot,
    ) -> Point {
        let patch = self.patch_for_buffer_range(point..=point, buffer);
        let edit = patch.edit_for_old_position(point);
        if point == edit.old.end {
            edit.new.end
        } else {
            edit.new.start
        }
    }

    pub fn base_text_point_to_buffer_point(
        &self,
        point: Point,
        buffer: &text::BufferSnapshot,
    ) -> Point {
        let patch = self.patch_for_base_text_range(point..=point, buffer);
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
        self.compute_uncommitted_index_edits_for_whitespace(
            unstaged_diff,
            stage,
            hunks,
            buffer,
            file_exists,
            false,
        )
    }

    pub fn compute_uncommitted_index_edits_for_whitespace(
        &self,
        unstaged_diff: &Self,
        stage: bool,
        hunks: &[DiffHunk],
        buffer: &text::BufferSnapshot,
        file_exists: bool,
        use_whitespace_diff_mode: bool,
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

        if use_whitespace_diff_mode && unstaged_diff.whitespace_diff_mode != WhitespaceDiffMode::None
        {
            let mut unstaged_hunk_cursor = unstaged_diff
                .active_hunks(true)
                .cursor::<DiffHunkSummary>(buffer);
            unstaged_hunk_cursor.next();

            while let Some(hunk) = hunks_iter.next() {
                let mut buffer_anchor_range = hunk.buffer_range.clone();
                let mut buffer_offset_range = buffer_anchor_range.to_offset(buffer);
                let mut head_base_range = hunk.diff_base_byte_range.clone();
                pending.push(PendingHunk::new(
                    buffer_anchor_range.clone(),
                    head_base_range.clone(),
                    version.clone(),
                    sense,
                ));

                unstaged_hunk_cursor.slice(&buffer_anchor_range.start, Bias::Left);
                let mut widened_buffer_range = false;

                loop {
                    if let Some(unstaged_hunk) = unstaged_hunk_cursor.item() {
                        let unstaged_hunk_offset_range = unstaged_hunk.buffer_range.to_offset(buffer);
                        if ranges_overlap(&unstaged_hunk_offset_range, &buffer_offset_range) {
                            if unstaged_hunk_offset_range.start < buffer_offset_range.start {
                                buffer_anchor_range.start = unstaged_hunk.buffer_range.start;
                                buffer_offset_range.start = unstaged_hunk_offset_range.start;
                                widened_buffer_range = true;
                            }
                            if unstaged_hunk_offset_range.end > buffer_offset_range.end {
                                buffer_anchor_range.end = unstaged_hunk.buffer_range.end;
                                buffer_offset_range.end = unstaged_hunk_offset_range.end;
                                widened_buffer_range = true;
                            }
                            unstaged_hunk_cursor.next();
                            continue;
                        }
                        if unstaged_hunk_offset_range.end < buffer_offset_range.start
                            || (unstaged_hunk_offset_range.end == buffer_offset_range.start
                                && (!unstaged_hunk_offset_range.is_empty()
                                    || !buffer_offset_range.is_empty()))
                        {
                            unstaged_hunk_cursor.next();
                            continue;
                        }
                    }

                    if let Some(next_hunk) = hunks_iter.peek()
                        && ranges_overlap(
                            &next_hunk.buffer_range.to_offset(buffer),
                            &buffer_offset_range,
                        )
                        && let Some(merged_hunk) = hunks_iter.next()
                    {
                        let next_hunk_offset_range =
                            merged_hunk.buffer_range.to_offset(buffer);
                        if next_hunk_offset_range.end > buffer_offset_range.end {
                            buffer_anchor_range.end = merged_hunk.buffer_range.end;
                            buffer_offset_range.end = next_hunk_offset_range.end;
                        }
                        head_base_range.start = head_base_range
                            .start
                            .min(merged_hunk.diff_base_byte_range.start);
                        head_base_range.end =
                            head_base_range.end.max(merged_hunk.diff_base_byte_range.end);
                        pending.push(PendingHunk::new(
                            merged_hunk.buffer_range.clone(),
                            merged_hunk.diff_base_byte_range.clone(),
                            version.clone(),
                            sense,
                        ));
                        continue;
                    }

                    break;
                }

                if !stage && widened_buffer_range {
                    let widened_head_range = self.base_text_range_for_buffer_range_for_whitespace(
                        buffer_anchor_range.clone(),
                        buffer,
                        use_whitespace_diff_mode,
                    );
                    head_base_range.start = head_base_range.start.min(widened_head_range.start);
                    head_base_range.end = head_base_range.end.max(widened_head_range.end);
                }

                let index_byte_range = unstaged_diff
                    .base_text_range_for_buffer_range_for_whitespace(
                        buffer_anchor_range,
                        buffer,
                        true,
                    );
                let mut index_end = index_byte_range.end.min(index_text.len());
                let mut index_start = index_byte_range.start.min(index_end);
                if !stage
                    && index_start == index_end
                    && buffer_offset_range.is_empty()
                    && !head_base_range.is_empty()
                    && index_start > 0
                {
                    let mut blank_start = index_start;
                    let mut row = index_text.offset_to_point(index_start).row;
                    if index_start == index_text.point_to_offset(Point::new(row, 0)) {
                        while row > 0 {
                            let previous_row_start =
                                index_text.point_to_offset(Point::new(row - 1, 0));
                            let previous_row_text: String = index_text
                                .chunks_in_range(previous_row_start..blank_start)
                                .collect();
                            let trimmed = previous_row_text.trim_end_matches('\n');
                            if !trimmed.chars().all(is_horizontal_whitespace) {
                                break;
                            }
                            blank_start = previous_row_start;
                            row -= 1;
                        }
                    }
                    if blank_start < index_start {
                        let gap_len = index_start - blank_start;
                        let gap: String = index_text
                            .chunks_in_range(blank_start..index_start)
                            .collect();
                        let head_end = head_base_range.end.min(head_text.len());
                        let head_start = head_base_range.start.min(head_end);
                        let head_prefix: String = head_text
                            .chunks_in_range(head_start.saturating_sub(gap_len)..head_start)
                            .collect();
                        let head_suffix: String = head_text
                            .chunks_in_range(head_end..(head_end + gap_len).min(head_text.len()))
                            .collect();
                        if head_prefix != gap && head_suffix == gap {
                            index_start = blank_start;
                            index_end = blank_start;
                        }
                    }
                }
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
                            .chunks_in_range(head_base_range)
                            .collect::<String>(),
                    )
                };

                push_disjoint_index_edit(&mut edits, index_byte_range, replacement_text);
            }

            #[cfg(debug_assertions)]
            debug_assert_index_edits_disjoint(&edits);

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

fn next_line_char_len(snapshot: &text::BufferSnapshot, point: Point) -> Option<u32> {
    let character = snapshot.chars_at(point).next()?;
    if character == '\n' || character == '\r' {
        None
    } else {
        Some(character.len_utf8() as u32)
    }
}

fn prev_alignment_hunk_can_trim(
    cursor: &sum_tree::Cursor<'_, '_, InternalDiffHunk, DiffHunkSummary>,
    previous_hunk: &InternalDiffHunk,
    original_snapshot: &text::BufferSnapshot,
    base_text: &text::BufferSnapshot,
    invert: bool,
) -> bool {
    let mut previous_old = previous_hunk.buffer_range.to_point(original_snapshot);
    let mut previous_new = previous_hunk.diff_base_byte_range.to_point(base_text);
    if invert {
        std::mem::swap(&mut previous_old, &mut previous_new);
    }
    if previous_old.start < previous_old.end && previous_new.start < previous_new.end {
        return true;
    }
    let (old_snapshot, new_snapshot) = if invert {
        (base_text, original_snapshot)
    } else {
        (original_snapshot, base_text)
    };
    let mut backward_cursor = cursor.clone();
    backward_cursor.prev();
    while let Some(earlier_hunk) = backward_cursor.prev_item() {
        let mut earlier_old = earlier_hunk.buffer_range.to_point(original_snapshot);
        let mut earlier_new = earlier_hunk.diff_base_byte_range.to_point(base_text);
        if invert {
            std::mem::swap(&mut earlier_old, &mut earlier_new);
        }
        if earlier_old.end < previous_old.start && earlier_new.end < previous_new.start {
            break;
        }
        let previous_non_empty_both =
            previous_old.start < previous_old.end && previous_new.start < previous_new.end;
        let can_advance_start = previous_non_empty_both
            && next_line_char_len(old_snapshot, previous_old.start).is_some_and(|step| {
                let nudged = Point::new(previous_old.start.row, previous_old.start.column + step);
                nudged <= previous_old.end && earlier_old.end < nudged
            })
            && next_line_char_len(new_snapshot, previous_new.start).is_some_and(|step| {
                let nudged = Point::new(previous_new.start.row, previous_new.start.column + step);
                nudged <= previous_new.end && earlier_new.end < nudged
            });
        if can_advance_start {
            break;
        }
        let earlier_can_shrink = earlier_old.start < earlier_old.end
            && earlier_new.start < earlier_new.end
            && earlier_old.end.column == 0
            && earlier_old.end.row > 0
            && earlier_new.end.column == 0
            && earlier_new.end.row > 0
            && old_snapshot.line_len(earlier_old.end.row - 1) > 0
            && new_snapshot.line_len(earlier_new.end.row - 1) > 0;
        if earlier_can_shrink {
            break;
        }
        previous_old.start = previous_old.start.min(earlier_old.start);
        previous_old.end = previous_old.end.max(earlier_old.end);
        previous_new.start = previous_new.start.min(earlier_new.start);
        previous_new.end = previous_new.end.max(earlier_new.end);
        if previous_old.start < previous_old.end && previous_new.start < previous_new.end {
            return true;
        }
        backward_cursor.prev();
    }
    false
}

fn separate_touching_edits(
    last: &mut Edit<Point>,
    last_can_trim_end: &mut bool,
    edit: &mut Edit<Point>,
    old_snapshot: &text::BufferSnapshot,
    new_snapshot: &text::BufferSnapshot,
) -> bool {
    if edit.old.start < edit.old.end
        && edit.new.start < edit.new.end
        && let Some(old_step) = next_line_char_len(old_snapshot, edit.old.start)
        && let Some(new_step) = next_line_char_len(new_snapshot, edit.new.start)
    {
        let nudged_old = Point::new(edit.old.start.row, edit.old.start.column + old_step);
        let nudged_new = Point::new(edit.new.start.row, edit.new.start.column + new_step);
        if nudged_old <= edit.old.end
            && nudged_new <= edit.new.end
            && last.old.end < nudged_old
            && last.new.end < nudged_new
        {
            edit.old.start = nudged_old;
            edit.new.start = nudged_new;
            return true;
        }
    }

    if *last_can_trim_end
        && last.old.end.column == 0
        && last.old.end.row > 0
        && last.new.end.column == 0
        && last.new.end.row > 0
    {
        let old_previous_len = old_snapshot.line_len(last.old.end.row - 1);
        let new_previous_len = new_snapshot.line_len(last.new.end.row - 1);
        if old_previous_len > 0 && new_previous_len > 0 {
            let trimmed_old = Point::new(last.old.end.row - 1, old_previous_len);
            let trimmed_new = Point::new(last.new.end.row - 1, new_previous_len);
            if last.old.start < trimmed_old
                && last.new.start < trimmed_new
                && trimmed_old < edit.old.start
                && trimmed_new < edit.new.start
            {
                last.old.end = trimmed_old;
                last.new.end = trimmed_new;
                return true;
            }
        }
    }

    false
}

fn push_disjoint_alignment_edit(
    edits: &mut Vec<Edit<Point>>,
    last_can_trim_end: &mut bool,
    mut edit: Edit<Point>,
    can_trim_end: bool,
    separate_touching: bool,
    old_snapshot: &text::BufferSnapshot,
    new_snapshot: &text::BufferSnapshot,
) {
    if let Some(last) = edits.last_mut()
        && (last.old.end >= edit.old.start || last.new.end >= edit.new.start)
    {
        if separate_touching
            && separate_touching_edits(
                last,
                last_can_trim_end,
                &mut edit,
                old_snapshot,
                new_snapshot,
            )
        {
            edits.push(edit);
            *last_can_trim_end = can_trim_end;
            return;
        }

        last.old.end = last.old.end.max(edit.old.end);
        last.new.end = last.new.end.max(edit.new.end);
        *last_can_trim_end = last.old.start < last.old.end && last.new.start < last.new.end;
    } else {
        edits.push(edit);
        *last_can_trim_end = can_trim_end;
    }
}

fn ranges_overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
    if a.is_empty() && b.is_empty() {
        a.start == b.start
    } else if a.is_empty() {
        b.start < a.start && a.start < b.end
    } else if b.is_empty() {
        a.start < b.start && b.start < a.end
    } else {
        a.start < b.end && b.start < a.end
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
        use_whitespace_diff_mode: bool,
        filter: impl 'a + Fn(&DiffHunkSummary) -> bool,
        buffer: &'a text::BufferSnapshot,
        secondary: Option<&'a Self>,
    ) -> impl 'a + Iterator<Item = DiffHunk> {
        let anchor_iter = hunks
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

        let mut secondary_cursor = None;
        if let Some(secondary) = secondary.as_ref() {
            let mut cursor = secondary
                .active_hunks(use_whitespace_diff_mode)
                .cursor::<DiffHunkSummary>(buffer);
            cursor.next();
            secondary_cursor = Some(cursor);
        }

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
                    let allow_boundary_touch = !use_whitespace_diff_mode
                        || self.whitespace_diff_mode
                            != WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;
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

fn compute_whitespace_and_alignment_hunks(
    diff_base: &str,
    diff_base_rope: &Rope,
    buffer: &text::BufferSnapshot,
    diff_options: &ResolvedDiffOptions,
) -> (SumTree<InternalDiffHunk>, SumTree<InternalDiffHunk>) {
    let buffer_text = buffer.as_rope().to_string();
    match diff_options.whitespace_diff_mode {
        WhitespaceDiffMode::None => (SumTree::new(buffer), SumTree::new(buffer)),
        WhitespaceDiffMode::TrimWhitespace => {
            let mut input = InternedInput::default();
            input.update_before(
                lines(diff_base)
                    .map(|line| line.trim_end_matches('\n').trim_matches(HORIZONTAL_WHITESPACE)),
            );
            input.update_after(
                lines(buffer_text.as_str())
                    .map(|line| line.trim_end_matches('\n').trim_matches(HORIZONTAL_WHITESPACE)),
            );
            let mut diff = Diff::compute(Algorithm::Histogram, &input);
            diff.postprocess_lines(&input);
            let mut sink = HunkSink::new(
                diff_base,
                diff_base_rope,
                buffer,
                diff_options.word_diff_options.as_ref(),
            );
            for hunk in diff.hunks() {
                sink.process_change(hunk.before, hunk.after);
            }
            let mut tree = SumTree::new(buffer);
            for hunk in sink.finish() {
                tree.push(hunk, buffer);
            }
            (tree.clone(), tree)
        }
        WhitespaceDiffMode::IgnoreWhitespace => {
            #[derive(Default)]
            struct NormalizedLine<'a> {
                raw: &'a str,
                tokens: Vec<&'a str>,
            }

            impl PartialEq for NormalizedLine<'_> {
                fn eq(&self, other: &Self) -> bool {
                    self.tokens == other.tokens
                }
            }

            impl Eq for NormalizedLine<'_> {}

            impl std::hash::Hash for NormalizedLine<'_> {
                fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                    self.tokens.hash(state);
                }
            }

            fn normalize_line<'a>(
                line: &'a str,
                scope: Option<language::LanguageScope>,
            ) -> NormalizedLine<'a> {
                NormalizedLine {
                    raw: line,
                    tokens: tokenize_with_newlines(line.trim_end_matches('\n'), scope)
                        .filter(|(token, _)| !token.chars().all(is_horizontal_whitespace))
                        .map(|(token, _)| token)
                        .collect(),
                }
            }

            let mut input = InternedInput::default();
            input.update_before(
                lines(diff_base)
                    .map(|line| normalize_line(line, diff_options.language_scope.clone())),
            );
            input.update_after(
                lines(buffer_text.as_str())
                    .map(|line| normalize_line(line, diff_options.language_scope.clone())),
            );
            let mut diff = Diff::compute(Algorithm::Histogram, &input);
            diff.postprocess_with_heuristic(
                &input,
                IndentHeuristic::new(|token| {
                    IndentLevel::for_ascii_line(
                        input.interner[token].raw.as_bytes().iter().copied(),
                        8,
                    )
                }),
            );
            let mut sink = HunkSink::new(
                diff_base,
                diff_base_rope,
                buffer,
                diff_options.word_diff_options.as_ref(),
            );
            for hunk in diff.hunks() {
                sink.process_change(hunk.before, hunk.after);
            }
            let mut tree = SumTree::new(buffer);
            for hunk in sink.finish() {
                tree.push(hunk, buffer);
            }
            (tree.clone(), tree)
        }
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines => {
            compute_ignore_whitespace_and_empty_lines_hunks(
                diff_base,
                diff_base_rope,
                &buffer_text,
                buffer,
                diff_options,
            )
        }
    }
}

struct IndexedToken<'a> {
    text: &'a str,
    row: u32,
}

fn collect_indexed_non_whitespace_tokens<'a>(
    text: &'a str,
    line_offsets: &[usize],
    language_scope: Option<language::LanguageScope>,
) -> Vec<IndexedToken<'a>> {
    let mut tokens = Vec::new();
    let mut row = 0usize;
    for (token, byte_range) in non_whitespace_tokens(text, language_scope) {
        while row + 2 < line_offsets.len() && byte_range.start >= line_offsets[row + 1] {
            row += 1;
        }
        tokens.push(IndexedToken {
            text: token,
            row: row as u32,
        });
    }
    tokens
}

#[derive(Clone, Debug)]
struct AlignmentRowEntry {
    old_rows: Range<u32>,
    new_rows: Range<u32>,
    visible: bool,
}

fn push_hidden_alignment_entry(
    entries: &mut Vec<AlignmentRowEntry>,
    old_rows: Range<u32>,
    new_rows: Range<u32>,
) {
    if old_rows.len() == new_rows.len() {
        return;
    }
    let has_empty_side = old_rows.is_empty() || new_rows.is_empty();
    if let Some(last) = entries.last_mut()
        && !last.visible
        && (last.old_rows.is_empty() || last.new_rows.is_empty()) == has_empty_side
        && (last.old_rows.end >= old_rows.start || last.new_rows.end >= new_rows.start)
    {
        last.old_rows.end = last.old_rows.end.max(old_rows.end);
        last.new_rows.end = last.new_rows.end.max(new_rows.end);
    } else {
        entries.push(AlignmentRowEntry {
            old_rows,
            new_rows,
            visible: false,
        });
    }
}

fn collect_hidden_gap_entries(
    gap_old: Range<u32>,
    gap_new: Range<u32>,
    matched_pairs: &[(usize, usize)],
    pair_index: &mut usize,
    before_tokens: &[IndexedToken],
    after_tokens: &[IndexedToken],
    entries: &mut Vec<AlignmentRowEntry>,
) {
    while *pair_index < matched_pairs.len() {
        let (before_token_index, after_token_index) = matched_pairs[*pair_index];
        if before_tokens[before_token_index].row < gap_old.start
            || after_tokens[after_token_index].row < gap_new.start
        {
            *pair_index += 1;
        } else {
            break;
        }
    }

    let mut current_old_row = gap_old.start;
    let mut current_new_row = gap_new.start;

    while *pair_index < matched_pairs.len() {
        let (before_token_index, after_token_index) = matched_pairs[*pair_index];
        let old_row = before_tokens[before_token_index].row;
        let new_row = after_tokens[after_token_index].row;
        if old_row >= gap_old.end || new_row >= gap_new.end {
            break;
        }

        let component_old_start = old_row;
        let mut component_old_end = old_row + 1;
        let component_new_start = new_row;
        let mut component_new_end = new_row + 1;
        *pair_index += 1;

        while *pair_index < matched_pairs.len() {
            let (next_before_token_index, next_after_token_index) = matched_pairs[*pair_index];
            let next_old_row = before_tokens[next_before_token_index].row;
            let next_new_row = after_tokens[next_after_token_index].row;
            if next_old_row >= gap_old.end || next_new_row >= gap_new.end {
                break;
            }
            if next_old_row < component_old_end || next_new_row < component_new_end {
                component_old_end = component_old_end.max(next_old_row + 1).min(gap_old.end);
                component_new_end = component_new_end.max(next_new_row + 1).min(gap_new.end);
                *pair_index += 1;
            } else {
                break;
            }
        }

        push_hidden_alignment_entry(
            entries,
            current_old_row..component_old_start,
            current_new_row..component_new_start,
        );
        push_hidden_alignment_entry(
            entries,
            component_old_start..component_old_end,
            component_new_start..component_new_end,
        );

        current_old_row = component_old_end;
        current_new_row = component_new_end;
    }

    push_hidden_alignment_entry(
        entries,
        current_old_row..gap_old.end,
        current_new_row..gap_new.end,
    );
}

fn union_row_range(target: &mut Option<Range<u32>>, min_row: u32, max_row: u32) -> bool {
    if min_row >= max_row {
        return false;
    }
    match target {
        Some(range) => {
            let mut changed = false;
            if min_row < range.start {
                range.start = min_row;
                changed = true;
            }
            if max_row > range.end {
                range.end = max_row;
                changed = true;
            }
            changed
        }
        None => {
            *target = Some(min_row..max_row);
            true
        }
    }
}

fn expand_rows_to_closure(
    old_rows: &mut Option<Range<u32>>,
    new_rows: &mut Option<Range<u32>>,
    old_row_to_new: &[(u32, u32)],
    new_row_to_old: &[(u32, u32)],
) {
    let mut checked_old: Option<Range<u32>> = old_rows
        .as_ref()
        .map(|range| range.start..range.start);
    let mut checked_new: Option<Range<u32>> = new_rows
        .as_ref()
        .map(|range| range.start..range.start);

    loop {
        let mut changed = false;

        if let Some(old_range) = old_rows.clone() {
            let (check_old_prefix, check_old_suffix) = match checked_old.as_mut() {
                Some(checked) => {
                    let prefix = old_range.start..checked.start;
                    let suffix = checked.end..old_range.end;
                    *checked = old_range;
                    (prefix, suffix)
                }
                None => {
                    checked_old = Some(old_range.clone());
                    (old_range, 0..0)
                }
            };
            for row in check_old_prefix.chain(check_old_suffix) {
                let (min_new, max_new) = old_row_to_new[row as usize];
                if union_row_range(new_rows, min_new, max_new) {
                    changed = true;
                }
            }
        }

        if let Some(new_range) = new_rows.clone() {
            let (check_new_prefix, check_new_suffix) = match checked_new.as_mut() {
                Some(checked) => {
                    let prefix = new_range.start..checked.start;
                    let suffix = checked.end..new_range.end;
                    *checked = new_range;
                    (prefix, suffix)
                }
                None => {
                    checked_new = Some(new_range.clone());
                    (new_range, 0..0)
                }
            };
            for row in check_new_prefix.chain(check_new_suffix) {
                let (min_old, max_old) = new_row_to_old[row as usize];
                if union_row_range(old_rows, min_old, max_old) {
                    changed = true;
                }
            }
        }

        if !changed {
            break;
        }
    }
}

fn compute_ignore_whitespace_and_empty_lines_hunks(
    diff_base: &str,
    diff_base_rope: &Rope,
    buffer_text: &str,
    buffer: &text::BufferSnapshot,
    diff_options: &ResolvedDiffOptions,
) -> (SumTree<InternalDiffHunk>, SumTree<InternalDiffHunk>) {
    let old_line_offsets = HunkSink::compute_line_offsets(diff_base);
    let new_line_offsets = HunkSink::compute_line_offsets(buffer_text);
    let old_line_count = old_line_offsets.len().saturating_sub(1) as u32;
    let new_line_count = new_line_offsets.len().saturating_sub(1) as u32;

    let before_tokens = collect_indexed_non_whitespace_tokens(
        diff_base,
        &old_line_offsets,
        diff_options.language_scope.clone(),
    );
    let after_tokens = collect_indexed_non_whitespace_tokens(
        buffer_text,
        &new_line_offsets,
        diff_options.language_scope.clone(),
    );

    let (visible_row_hunks, matched_pairs): (Vec<(Range<u32>, Range<u32>)>, Vec<(usize, usize)>) =
        if before_tokens.len() == after_tokens.len()
            && before_tokens
                .iter()
                .zip(&after_tokens)
                .all(|(before, after)| before.text == after.text)
        {
            (
                Vec::new(),
                (0..before_tokens.len()).map(|index| (index, index)).collect(),
            )
        } else {
            let mut token_input = InternedInput::default();
            token_input.update_before(before_tokens.iter().map(|token| token.text));
            token_input.update_after(after_tokens.iter().map(|token| token.text));
            let token_diff = Diff::compute(Algorithm::Histogram, &token_input);

            let raw_token_hunks: Vec<_> = token_diff
                .hunks()
                .map(|hunk| (hunk.before, hunk.after))
                .collect();

            let mut matched_pairs = Vec::new();
            let mut old_cursor = 0usize;
            let mut new_cursor = 0usize;
            for (before_range, after_range) in &raw_token_hunks {
                while old_cursor < before_range.start as usize
                    && new_cursor < after_range.start as usize
                {
                    matched_pairs.push((old_cursor, new_cursor));
                    old_cursor += 1;
                    new_cursor += 1;
                }
                old_cursor = before_range.end as usize;
                new_cursor = after_range.end as usize;
            }
            while old_cursor < before_tokens.len() && new_cursor < after_tokens.len() {
                matched_pairs.push((old_cursor, new_cursor));
                old_cursor += 1;
                new_cursor += 1;
            }

            let mut old_row_to_new = vec![(u32::MAX, 0u32); old_line_count as usize];
            let mut new_row_to_old = vec![(u32::MAX, 0u32); new_line_count as usize];
            for &(before_token_index, after_token_index) in &matched_pairs {
                let old_row = before_tokens[before_token_index].row;
                let new_row = after_tokens[after_token_index].row;
                let old_slot = &mut old_row_to_new[old_row as usize];
                old_slot.0 = old_slot.0.min(new_row);
                old_slot.1 = old_slot.1.max(new_row + 1);
                let new_slot = &mut new_row_to_old[new_row as usize];
                new_slot.0 = new_slot.0.min(old_row);
                new_slot.1 = new_slot.1.max(old_row + 1);
            }

            let mut visible_hunks: Vec<(Range<u32>, Range<u32>)> = Vec::new();
            for (before_token_range, after_token_range) in raw_token_hunks {
                let mut old_rows = (!before_token_range.is_empty()).then(|| {
                    let start_row = before_tokens[before_token_range.start as usize].row;
                    let end_row = before_tokens[before_token_range.end as usize - 1].row + 1;
                    start_row..end_row
                });
                let mut new_rows = (!after_token_range.is_empty()).then(|| {
                    let start_row = after_tokens[after_token_range.start as usize].row;
                    let end_row = after_tokens[after_token_range.end as usize - 1].row + 1;
                    start_row..end_row
                });

                expand_rows_to_closure(
                    &mut old_rows,
                    &mut new_rows,
                    &old_row_to_new,
                    &new_row_to_old,
                );

                let mut expanded_split = false;
                if old_rows.is_none() {
                    if before_token_range.start == 0 {
                        old_rows = Some(0..0);
                    } else {
                        let token_start = before_token_range.start as usize;
                        let previous_row = before_tokens[token_start - 1].row;
                        if token_start < before_tokens.len()
                            && before_tokens[token_start].row == previous_row
                        {
                            old_rows = Some(previous_row..(previous_row + 1));
                            expanded_split = true;
                        } else {
                            let row = previous_row + 1;
                            old_rows = Some(row..row);
                        }
                    }
                }
                if new_rows.is_none() {
                    if after_token_range.start == 0 {
                        new_rows = Some(0..0);
                    } else {
                        let token_start = after_token_range.start as usize;
                        let previous_row = after_tokens[token_start - 1].row;
                        if token_start < after_tokens.len()
                            && after_tokens[token_start].row == previous_row
                        {
                            new_rows = Some(previous_row..(previous_row + 1));
                            expanded_split = true;
                        } else {
                            let row = previous_row + 1;
                            new_rows = Some(row..row);
                        }
                    }
                }
                if expanded_split {
                    expand_rows_to_closure(
                        &mut old_rows,
                        &mut new_rows,
                        &old_row_to_new,
                        &new_row_to_old,
                    );
                }

                let mut current_old = old_rows.unwrap_or(0..0);
                let mut current_new = new_rows.unwrap_or(0..0);
                while let Some((last_old, last_new)) = visible_hunks.last()
                    && (current_old.start < last_old.end
                        || current_new.start < last_new.end
                        || (current_old.start == last_old.end
                            && current_new.start == last_new.end))
                    && let Some((last_old, last_new)) = visible_hunks.pop()
                {
                    current_old.start = current_old.start.min(last_old.start);
                    current_old.end = current_old.end.max(last_old.end);
                    current_new.start = current_new.start.min(last_new.start);
                    current_new.end = current_new.end.max(last_new.end);
                }
                visible_hunks.push((current_old, current_new));
            }

            // Re-filter matched_pairs to pairs strictly outside merged visible hunks.
            let mut covered_old = HashSet::new();
            let mut covered_new = HashSet::new();
            for (old_rows, new_rows) in &visible_hunks {
                for row in old_rows.clone() {
                    covered_old.insert(row);
                }
                for row in new_rows.clone() {
                    covered_new.insert(row);
                }
            }
            matched_pairs.retain(|&(before_token_index, after_token_index)| {
                !covered_old.contains(&before_tokens[before_token_index].row)
                    && !covered_new.contains(&after_tokens[after_token_index].row)
            });

            (visible_hunks, matched_pairs)
        };

    let mut whitespace_tree = SumTree::new(buffer);
    for (old_rows, new_rows) in &visible_row_hunks {
        let diff_base_byte_range =
            old_line_offsets[old_rows.start as usize]..old_line_offsets[old_rows.end as usize];
        let hunk = build_internal_hunk(
            diff_base_byte_range,
            old_rows.len(),
            new_rows.clone(),
            diff_base_rope,
            buffer,
            diff_options.word_diff_options.as_ref(),
            true,
        );
        whitespace_tree.push(hunk, buffer);
    }

    let mut raw_entries = Vec::new();
    let mut pair_index = 0usize;
    let mut previous_old_row = 0u32;
    let mut previous_new_row = 0u32;
    for (visible_old_rows, visible_new_rows) in &visible_row_hunks {
        collect_hidden_gap_entries(
            previous_old_row..visible_old_rows.start,
            previous_new_row..visible_new_rows.start,
            &matched_pairs,
            &mut pair_index,
            &before_tokens,
            &after_tokens,
            &mut raw_entries,
        );
        raw_entries.push(AlignmentRowEntry {
            old_rows: visible_old_rows.clone(),
            new_rows: visible_new_rows.clone(),
            visible: true,
        });
        previous_old_row = visible_old_rows.end;
        previous_new_row = visible_new_rows.end;
    }
    collect_hidden_gap_entries(
        previous_old_row..old_line_count,
        previous_new_row..new_line_count,
        &matched_pairs,
        &mut pair_index,
        &before_tokens,
        &after_tokens,
        &mut raw_entries,
    );

    let mut alignment_tree = SumTree::new(buffer);
    for entry in raw_entries {
        let old_bytes = old_line_offsets[entry.old_rows.start as usize]
            ..old_line_offsets[entry.old_rows.end as usize];
        let new_bytes = new_line_offsets[entry.new_rows.start as usize]
            ..new_line_offsets[entry.new_rows.end as usize];

        let hunk = if entry.visible {
            build_internal_hunk(
                old_bytes,
                entry.old_rows.len(),
                entry.new_rows,
                diff_base_rope,
                buffer,
                None,
                true,
            )
        } else {
            let start_point = buffer.offset_to_point(new_bytes.start);
            let end_point = buffer.offset_to_point(new_bytes.end);
            let buffer_range = buffer.anchor_before(start_point)..buffer.anchor_before(end_point);
            InternalDiffHunk {
                buffer_range,
                diff_base_byte_range: old_bytes.clone(),
                diff_base_point_range: diff_base_rope.offset_to_point(old_bytes.start)
                    ..diff_base_rope.offset_to_point(old_bytes.end),
                base_word_diffs: Vec::default(),
                buffer_word_diffs: Vec::default(),
            }
        };
        alignment_tree.push(hunk, buffer);
    }

    (whitespace_tree, alignment_tree)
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
        }
    }

    pub fn set_file(&mut self, file: Option<Arc<dyn language::File>>) {
        self.file = file;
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
            whitespace_hunks: None,
            alignment_hunks: None,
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

    pub fn set_secondary_diff(&mut self, diff: Entity<BufferDiff>) {
        self.secondary_diff = Some(diff);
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
        cx.emit(BufferDiffEvent::DiffChanged(DiffChanged {
            changed_range: Some(changed_range.clone()),
            base_text_changed_range: Some(base_text_changed_range),
            extended_range: Some(changed_range),
            base_text_changed: false,
        }));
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
            cx.emit(BufferDiffEvent::DiffChanged(DiffChanged {
                changed_range: changed_range.clone(),
                base_text_changed_range: Some(base_start..base_end),
                extended_range: changed_range,
                base_text_changed: false,
            }));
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
        let collect_hunks = |use_whitespace_diff_mode: bool| {
            snapshot
                .hunks_intersecting_range_for_whitespace(
                    full_range.clone(),
                    buffer,
                    use_whitespace_diff_mode,
                )
                .filter(|hunk| {
                    !((stage && hunk.secondary_status == DiffHunkSecondaryStatus::NoSecondaryHunk)
                        || (!stage
                            && hunk.secondary_status == DiffHunkSecondaryStatus::HasSecondaryHunk))
                })
                .map(|hunk| {
                    PendingHunk::new(
                        hunk.buffer_range,
                        hunk.diff_base_byte_range,
                        version.clone(),
                        sense,
                    )
                })
        };
        let mut hunks: Vec<PendingHunk> = collect_hunks(false).collect();
        if snapshot.whitespace_hunks.is_some() {
            hunks.extend(collect_hunks(true));
        }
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
        let collect_hunks = |use_whitespace_diff_mode: bool| {
            snapshot
                .raw_hunks_intersecting_range_for_whitespace(
                    full_range.clone(),
                    buffer,
                    use_whitespace_diff_mode,
                )
                .map(|hunk| {
                    PendingHunk::new(
                        hunk.buffer_range,
                        hunk.diff_base_byte_range,
                        version.clone(),
                        PendingSense::Suppress,
                    )
                })
        };
        let mut hunks: Vec<PendingHunk> = collect_hunks(false).collect();
        if snapshot.whitespace_hunks.is_some() {
            hunks.extend(collect_hunks(true));
        }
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

        let language = base_text_snapshot.language();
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
        let buffer_snapshot = buffer.clone();
        let base_text_snapshot = base_text_snapshot.clone();
        let base_text_exists = base_text.is_some();
        let (unchanged_hunks, unchanged_whitespace) = self
            .diff_snapshot
            .as_ref()
            .and_then(|diff_snapshot| {
                if diff_snapshot.base_text_exists == base_text_exists
                    && diff_snapshot.base_text.version() == base_text_snapshot.version()
                    && diff_snapshot.buffer_snapshot.version() == buffer_snapshot.version()
                    && diff_snapshot.word_diff_enabled == word_diff_enabled
                    && diff_snapshot.base_text.language().map(|language| language.name())
                        == base_text_snapshot.language().map(|language| language.name())
                {
                    let unchanged_whitespace =
                        (diff_snapshot.whitespace_diff_mode == whitespace_diff_mode).then(|| {
                            (
                                diff_snapshot.whitespace_hunks.clone(),
                                diff_snapshot.alignment_hunks.clone(),
                            )
                        });
                    Some((Some(diff_snapshot.hunks.clone()), unchanged_whitespace))
                } else {
                    None
                }
            })
            .unwrap_or((None, None));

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

            BufferDiffUpdate {
                hunks,
                whitespace_diff_mode,
                word_diff_enabled,
                whitespace_hunks,
                alignment_hunks,
                base_text: base_text_snapshot,
                base_text_exists,
                buffer_snapshot,
            }
        })
    }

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
            whitespace_hunks: new_whitespace_hunks,
            alignment_hunks: new_alignment_hunks,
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
                whitespace_hunks: None,
                alignment_hunks: None,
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
            whitespace_hunks: new_whitespace_hunks,
            alignment_hunks: new_alignment_hunks,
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
                if old_snapshot.whitespace_diff_mode != new_snapshot.whitespace_diff_mode
                    || old_snapshot.whitespace_diff_mode != WhitespaceDiffMode::None
                    || new_snapshot.whitespace_diff_mode != WhitespaceDiffMode::None
                {
                    let whitespace_changed = compare_hunks(
                        new_snapshot.active_hunks(true),
                        old_snapshot.active_hunks(true),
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
            let (raw_hunk_range, raw_base_range) =
                old_snapshot.range_to_hunk_range(secondary_changed_range.clone(), buffer);
            union_optional_anchor_ranges(&mut changed_range, raw_hunk_range.clone(), buffer);
            union_optional_byte_ranges(&mut base_text_changed_range, raw_base_range);
            union_optional_anchor_ranges(&mut extended_range, raw_hunk_range, buffer);

            if old_snapshot.whitespace_diff_mode != WhitespaceDiffMode::None
                || new_snapshot.whitespace_diff_mode != WhitespaceDiffMode::None
            {
                let (whitespace_hunk_range, whitespace_base_range) = old_snapshot
                    .range_to_hunk_range_for_whitespace(secondary_changed_range, buffer, true);
                union_optional_anchor_ranges(
                    &mut changed_range,
                    whitespace_hunk_range.clone(),
                    buffer,
                );
                union_optional_byte_ranges(&mut base_text_changed_range, whitespace_base_range);
                union_optional_anchor_ranges(&mut extended_range, whitespace_hunk_range, buffer);
            }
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
        cx.emit(BufferDiffEvent::DiffChanged(result));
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
        self.changed_row_counts_for_whitespace(false)
    }

    pub fn changed_row_counts_for_whitespace(&self, use_whitespace_diff_mode: bool) -> (u32, u32) {
        self.diff_snapshot
            .as_ref()
            .map_or((0, 0), |diff_snapshot| {
                diff_snapshot.changed_row_counts_for_whitespace(use_whitespace_diff_mode)
            })
    }

    pub fn snapshot(&self, cx: &App) -> BufferDiffSnapshot {
        let mut snapshot = self.diff_snapshot.clone().unwrap_or_else(|| {
            let base_text = self.base_text_buffer.read(cx).snapshot();
            BufferDiffSnapshot {
                hunks: SumTree::new(&self.buffer_snapshot),
                whitespace_diff_mode: WhitespaceDiffMode::None,
                word_diff_enabled: true,
                whitespace_hunks: None,
                alignment_hunks: None,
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
                diff.set_secondary_diff(unstaged_diff);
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
            diff.set_secondary_diff(unstaged_diff);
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
            diff.set_secondary_diff(unstaged_diff);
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
            diff.set_secondary_diff(unstaged_diff.clone());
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

            let optimized_patch = diff.patch_for_buffer_range(range.clone(), &buffer_snapshot);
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

            let optimized_patch = diff.patch_for_base_text_range(range.clone(), &buffer_snapshot);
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
        snapshot.buffer_point_to_base_text_range(Point::new(0, 0), &buffer_snapshot);
        snapshot.buffer_point_to_base_text_range(Point::new(1, 0), &buffer_snapshot);
    }

    #[gpui::test]
    async fn test_whitespace_diff_modes_corpus(cx: &mut gpui::TestAppContext) {
        use gpui::BorrowAppContext as _;
        use settings::SettingsStore;

        cx.update(|cx| {
            let store = SettingsStore::new(cx, &settings::default_settings());
            cx.set_global(store);
        });

        #[derive(Debug, PartialEq, Eq)]
        struct HunkExpectation {
            base_rows: Range<u32>,
            buffer_rows: Range<u32>,
            base_words: Vec<String>,
            buffer_words: Vec<String>,
        }

        async fn run_case(
            base_text: Option<&str>,
            buffer_text: &str,
            mode: WhitespaceDiffMode,
            word_diff_enabled: bool,
            cx: &mut gpui::TestAppContext,
        ) -> (Vec<HunkExpectation>, BufferDiffSnapshot, text::BufferSnapshot) {
            let mode_name = match mode {
                WhitespaceDiffMode::None => "none",
                WhitespaceDiffMode::TrimWhitespace => "trim_whitespace",
                WhitespaceDiffMode::IgnoreWhitespace => "ignore_whitespace",
                WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines => {
                    "ignore_whitespace_and_empty_lines"
                }
            };
            let user_settings = format!(
                r#"{{"whitespace_diff_mode": "{mode_name}", "word_diff_enabled": {word_diff_enabled}}}"#
            );
            cx.update(|cx| {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.set_user_settings(&user_settings, cx).unwrap();
                });
            });
            let buffer = Buffer::new(
                ReplicaId::LOCAL,
                BufferId::new(1).unwrap(),
                buffer_text.to_string(),
            );
            let buffer_snapshot = buffer.snapshot();
            let diff = cx.new(|cx| BufferDiff::new(&buffer_snapshot, None, None, cx));
            diff.update(cx, |diff, cx| {
                diff.set_base_text(base_text.map(Arc::from), buffer_snapshot.clone(), cx)
            })
            .await;
            cx.run_until_parked();
            let diff_snapshot = diff.read_with(cx, |diff, cx| diff.snapshot(cx));
            let base_rope = base_text.map(Rope::from).unwrap_or_default();
            let base_str = base_text.unwrap_or_default();
            let buffer_str = buffer_snapshot.text();
            let hunks = diff_snapshot
                .hunks_for_whitespace(&buffer_snapshot, true)
                .map(|hunk| {
                    let base_start_row = base_rope
                        .offset_to_point(hunk.diff_base_byte_range.start)
                        .row;
                    let base_end_row =
                        base_rope.offset_to_point(hunk.diff_base_byte_range.end).row;
                    let buffer_point_range = hunk.buffer_range.to_point(&buffer_snapshot);
                    let base_hunk_slice = &base_str[hunk.diff_base_byte_range.clone()];
                    let base_words = hunk
                        .base_word_diffs
                        .iter()
                        .map(|range| base_hunk_slice[range.clone()].to_string())
                        .collect();
                    let buffer_words = hunk
                        .buffer_word_diffs
                        .iter()
                        .map(|range| {
                            let offset_range = range.to_offset(&buffer_snapshot);
                            buffer_str[offset_range].to_string()
                        })
                        .collect();
                    HunkExpectation {
                        base_rows: base_start_row..base_end_row,
                        buffer_rows: buffer_point_range.start.row..buffer_point_range.end.row,
                        base_words,
                        buffer_words,
                    }
                })
                .collect();
            (hunks, diff_snapshot, buffer_snapshot.clone())
        }

        // Case 1: leading & trailing whitespace only
        let before = "    println!(\"hello\");\n";
        let after = "      println!(\"hello\");  \n";
        let (hunks, snapshot, _) =
            run_case(Some(before), after, WhitespaceDiffMode::None, true, cx).await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(snapshot.changed_row_counts_for_whitespace(true), (1, 1));
        for mode in [
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            let (hunks, snapshot, _) = run_case(Some(before), after, mode, true, cx).await;
            assert!(hunks.is_empty(), "mode {mode:?} should hide Case 1");
            assert!(!snapshot.is_empty());
            assert!(snapshot.is_empty_for_whitespace(true));
            assert_eq!(snapshot.changed_row_counts_for_whitespace(true), (0, 0));
        }

        // Case 2: leading/trailing whitespace + code edit on same line
        let before = "let count = 1;\n";
        let after = "    let count = 2;  \n";
        for mode in [
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].base_words, vec!["1"]);
            assert_eq!(hunks[0].buffer_words, vec!["2"]);
        }

        // Case 3: interior horizontal spaces only
        let before = "let x = 1;\n";
        let after = "let x         = 1;\n";
        for mode in [WhitespaceDiffMode::None, WhitespaceDiffMode::TrimWhitespace] {
            let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
        }
        for mode in [
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
            assert!(hunks.is_empty(), "mode {mode:?} should hide Case 3");
        }

        // Case 4: interior spaces + code edit
        let before = "let total = price + tax;\n";
        let after = "let total   =   price + fee;\n";
        for mode in [
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].base_words, vec!["tax"]);
            assert_eq!(hunks[0].buffer_words, vec!["fee"]);
        }

        // Case 5: single-line word join
        let before = "let foo bar = 1;\n";
        let after = "let foobar = 1;\n";
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1, "mode {mode:?} must preserve word boundaries");
        }

        // Case 6: empty and whitespace-only blank lines
        let before = "fn a() {\n    return;\n}\n";
        let after = "fn a() {\n\n   \n    return;\n}\n";
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
        ] {
            let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].buffer_rows, 1..3);
        }
        let (hunks, _, _) = run_case(
            Some(before),
            after,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert!(hunks.is_empty());

        // Case 6b: reverse blank-line removal
        let case6b_before = "fn a() {}\n\n    \nfn b() {}\n";
        let case6b_after = "fn a() {}\nfn b() {}\n";
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
        ] {
            let (hunks, _, _) = run_case(Some(case6b_before), case6b_after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].base_rows, 1..3);
            assert_eq!(hunks[0].buffer_rows, 1..1);
        }
        let (hunks, _, _) = run_case(
            Some(case6b_before),
            case6b_after,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert!(hunks.is_empty());

        // Case 7: multi-line wrap without code edit
        let case7_before = "let result = compute(alpha, beta, gamma);\n";
        let case7_after = "let result = compute(\n    alpha,\n    beta,\n    gamma\n);\n";
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
        ] {
            let (hunks, _, _) = run_case(Some(case7_before), case7_after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].base_rows, 0..1);
            assert_eq!(hunks[0].buffer_rows, 0..5);
        }
        let (hunks, _, _) = run_case(
            Some(case7_before),
            case7_after,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert!(hunks.is_empty());

        // Case 7b: leading, interior tabs/spaces, and blank lines combined
        let before = "fn b() {\n    let x = 1;\n    let y = 2;\n}\n";
        let after = "\nfn b() {\n\t\tlet\tx=1;\n  \n\t\tlet y  =  2;\n}\n\n";
        let (hunks, _, _) = run_case(
            Some(before),
            after,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert!(hunks.is_empty());

        // Case 8: multi-line word join
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
        ] {
            let (hunks, _, _) = run_case(Some("foo\nbar\n"), "foobar\n", mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].base_rows, 0..2);
            assert_eq!(hunks[0].buffer_rows, 0..1);
            assert!(hunks[0].base_words.is_empty());
            assert!(hunks[0].buffer_words.is_empty());
        }
        let (hunks, _, _) = run_case(
            Some("foo\nbar\n"),
            "foobar\n",
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 0..2);
        assert_eq!(hunks[0].buffer_rows, 0..1);
        assert_eq!(hunks[0].base_words, vec!["foo", "bar"]);
        assert_eq!(hunks[0].buffer_words, vec!["foobar"]);

        // Case 9: multi-line wrap with code edit
        let before = "let result = compute(alpha, beta, gamma);\n";
        let after = "let result = compute(\n    alpha,\n    delta,\n    gamma\n);\n";
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
        ] {
            let (hunks, _, _) = run_case(Some(before), after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].base_rows, 0..1);
            assert_eq!(hunks[0].buffer_rows, 0..5);
            assert!(hunks[0].base_words.is_empty());
            assert!(hunks[0].buffer_words.is_empty());
        }
        let (hunks, _, _) = run_case(
            Some(before),
            after,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 0..1);
        assert_eq!(hunks[0].buffer_rows, 0..5);
        assert_eq!(hunks[0].base_words, vec!["beta"]);
        assert_eq!(hunks[0].buffer_words, vec!["delta"]);

        let stage_whitespace_hunks =
            |base: &str, current: &str, cx: &mut gpui::TestAppContext| -> String {
                let buffer = Buffer::new(
                    ReplicaId::LOCAL,
                    BufferId::new(2).unwrap(),
                    current.to_string(),
                );
                let buffer_snapshot = buffer.snapshot();
                let unstaged =
                    cx.new(|cx| BufferDiff::new_with_base_text(base, &buffer_snapshot, cx));
                let uncommitted = cx.new(|cx| {
                    let mut diff = BufferDiff::new_with_base_text(base, &buffer_snapshot, cx);
                    diff.set_secondary_diff(unstaged.clone());
                    diff
                });
                let unstaged_snapshot = unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
                let uncommitted_snapshot =
                    uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
                let diff_hunks: Vec<_> = uncommitted_snapshot
                    .hunks_for_whitespace(&buffer_snapshot, true)
                    .collect();
                let (edits, _) = uncommitted_snapshot
                    .compute_uncommitted_index_edits_for_whitespace(
                        &unstaged_snapshot,
                        true,
                        &diff_hunks,
                        &buffer_snapshot,
                        true,
                        true,
                    );
                let mut staged = base.to_string();
                for (range, replacement) in edits.unwrap().into_iter().rev() {
                    staged.replace_range(range, &replacement);
                }
                staged
            };

        // Case 10: re-indented block containing one edited line
        let case10_before = "fn process() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n";
        let case10_after =
            "fn process() {\n        let a = 1;\n        let b = 20;\n        let c = 3;\n}\n";
        let (hunks, _, _) = run_case(
            Some(case10_before),
            case10_after,
            WhitespaceDiffMode::None,
            true,
            cx,
        )
        .await;
        assert_eq!(hunks[0].base_rows, 1..4);
        assert_eq!(hunks[0].buffer_rows, 1..4);
        for mode in [
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            let (hunks, _, _) = run_case(Some(case10_before), case10_after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].base_rows, 2..3);
            assert_eq!(hunks[0].buffer_rows, 2..3);
            assert_eq!(hunks[0].base_words, vec!["2"]);
            assert_eq!(hunks[0].buffer_words, vec!["20"]);

            assert_eq!(
                stage_whitespace_hunks(case10_before, case10_after, cx),
                "fn process() {\n    let a = 1;\n        let b = 20;\n    let c = 3;\n}\n"
            );
        }

        // Case 11: line wrap adjacent to edited line
        let case11_before = "fn run() {\n    let x = foo(a, b);\n    let y = 10;\n}\n";
        let case11_after =
            "fn run() {\n    let x = foo(\n        a,\n        b\n    );\n    let y = 20;\n}\n";
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
        ] {
            let (hunks, _, _) = run_case(Some(case11_before), case11_after, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].base_rows, 1..3);
            assert_eq!(hunks[0].buffer_rows, 1..6);
        }
        let (hunks, snapshot, buffer_snapshot) = run_case(
            Some(case11_before),
            case11_after,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].base_rows, 2..3);
        assert_eq!(hunks[0].buffer_rows, 5..6);
        assert_eq!(hunks[0].base_words, vec!["10"]);
        assert_eq!(hunks[0].buffer_words, vec!["20"]);
        let alignment = snapshot
            .active_alignment_hunks(true)
            .iter()
            .map(|hunk| {
                let base_rope = Rope::from(case11_before);
                (
                    base_rope.offset_to_point(hunk.diff_base_byte_range.start)
                        ..base_rope.offset_to_point(hunk.diff_base_byte_range.end),
                    hunk.buffer_range.to_point(&buffer_snapshot),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            alignment,
            vec![
                (
                    Point::new(1, 0)..Point::new(2, 0),
                    Point::new(1, 0)..Point::new(5, 0),
                ),
                (
                    Point::new(2, 0)..Point::new(3, 0),
                    Point::new(5, 0)..Point::new(6, 0),
                ),
            ]
        );
        assert_eq!(
            snapshot
                .patch_for_buffer_range(Point::new(0, 0)..=Point::new(6, 0), &buffer_snapshot)
                .edits()
                .len(),
            2
        );
        assert_eq!(
            stage_whitespace_hunks(case11_before, case11_after, cx),
            "fn run() {\n    let x = foo(a, b);\n    let y = 20;\n}\n"
        );

        // Case 12: reflow across raw hunk boundary
        let case12_before = "f(x,\n  x,\n  y);\n";
        let case12_after = "f(\n  x,\n  x, y);\n";
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
        ] {
            let (hunks, _, _) = run_case(Some(case12_before), case12_after, mode, true, cx).await;
            assert_eq!(hunks.len(), 2);
        }
        let (hunks, _, _) = run_case(
            Some(case12_before),
            case12_after,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert!(hunks.is_empty());

        // Case 13a & 13b: pure insertion & deletion next to a hidden wrap
        let case13_unwrapped = "f(a, b);\nend();\n";
        let case13_wrapped = "f(\n  a, b\n);\ncheck();\nend();\n";
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
        ] {
            let (hunks, _, _) =
                run_case(Some(case13_unwrapped), case13_wrapped, mode, true, cx).await;
            assert_eq!(hunks.len(), 1);
            assert_eq!(hunks[0].base_rows, 0..1);
            assert_eq!(hunks[0].buffer_rows, 0..4);

            let (hunks_rev, _, _) =
                run_case(Some(case13_wrapped), case13_unwrapped, mode, true, cx).await;
            assert_eq!(hunks_rev.len(), 1);
            assert_eq!(hunks_rev[0].base_rows, 0..4);
            assert_eq!(hunks_rev[0].buffer_rows, 0..1);
        }
        let (hunks_13a, snapshot_13a, buffer_snapshot_13a) = run_case(
            Some(case13_unwrapped),
            case13_wrapped,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert_eq!(hunks_13a.len(), 1);
        assert_eq!(hunks_13a[0].base_rows, 1..1);
        assert_eq!(hunks_13a[0].buffer_rows, 3..4);
        assert!(hunks_13a[0].buffer_words.is_empty());
        let alignment_13a = snapshot_13a
            .active_alignment_hunks(true)
            .iter()
            .map(|hunk| {
                let base_rope = Rope::from(case13_unwrapped);
                (
                    base_rope.offset_to_point(hunk.diff_base_byte_range.start)
                        ..base_rope.offset_to_point(hunk.diff_base_byte_range.end),
                    hunk.buffer_range.to_point(&buffer_snapshot_13a),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            alignment_13a,
            vec![
                (
                    Point::new(0, 0)..Point::new(1, 0),
                    Point::new(0, 0)..Point::new(3, 0),
                ),
                (
                    Point::new(1, 0)..Point::new(1, 0),
                    Point::new(3, 0)..Point::new(4, 0),
                ),
            ]
        );
        assert_eq!(
            snapshot_13a
                .patch_for_buffer_range(Point::new(0, 0)..=Point::new(4, 0), &buffer_snapshot_13a)
                .edits()
                .len(),
            2
        );
        assert_eq!(
            stage_whitespace_hunks(case13_unwrapped, case13_wrapped, cx),
            "f(a, b);\ncheck();\nend();\n"
        );

        let (hunks_13b, _, _) = run_case(
            Some(case13_wrapped),
            case13_unwrapped,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
            true,
            cx,
        )
        .await;
        assert_eq!(hunks_13b.len(), 1);
        assert_eq!(hunks_13b[0].base_rows, 3..4);
        assert_eq!(hunks_13b[0].buffer_rows, 1..1);
        assert!(hunks_13b[0].base_words.is_empty());
        assert_eq!(
            stage_whitespace_hunks(case13_wrapped, case13_unwrapped, cx),
            "f(\n  a, b\n);\nend();\n"
        );

        // Case 14: tabs + multi-byte UTF-8 + word_diff_enabled = false
        let case14_before = "\tlet café = 1;\t\n";
        let case14_after = "    let café = 2;  \n";
        let (hunks, _, _) = run_case(
            Some(case14_before),
            case14_after,
            WhitespaceDiffMode::TrimWhitespace,
            true,
            cx,
        )
        .await;
        assert_eq!(hunks[0].base_words, vec!["1"]);
        assert_eq!(hunks[0].buffer_words, vec!["2"]);
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            let (hunks_no_words, _, _) =
                run_case(Some(case14_before), case14_after, mode, false, cx).await;
            assert_eq!(hunks_no_words.len(), 1);
            assert!(hunks_no_words[0].base_words.is_empty());
            assert!(hunks_no_words[0].buffer_words.is_empty());
        }

        // Case 15a & 15b: empty created / deleted files
        for mode in [
            WhitespaceDiffMode::None,
            WhitespaceDiffMode::TrimWhitespace,
            WhitespaceDiffMode::IgnoreWhitespace,
            WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        ] {
            let (created_hunks, created_snapshot, created_buffer_snapshot) =
                run_case(None, "", mode, true, cx).await;
            assert_eq!(created_hunks.len(), 1);
            assert_eq!(created_hunks[0].base_rows, 0..0);
            assert_eq!(created_hunks[0].buffer_rows, 0..0);
            assert!(!created_snapshot.is_empty());
            assert!(!created_snapshot.is_empty_for_whitespace(true));
            let resolved_created: Vec<_> = created_snapshot
                .hunks_for_whitespace(&created_buffer_snapshot, true)
                .collect();
            assert_eq!(resolved_created.len(), 1);
            assert!(resolved_created[0].is_created_file());

            let (deleted_hunks, deleted_snapshot, _) =
                run_case(Some(""), "", mode, true, cx).await;
            assert!(deleted_hunks.is_empty());
            assert!(deleted_snapshot.is_empty());
            assert!(deleted_snapshot.is_empty_for_whitespace(true));
        }
    }

    #[gpui::test]
    async fn test_whitespace_diff_cache_reuse_and_dual_invalidation(cx: &mut gpui::TestAppContext) {
        use gpui::BorrowAppContext as _;
        use settings::SettingsStore;

        cx.update(|cx| {
            let store = SettingsStore::new(cx, &settings::default_settings());
            cx.set_global(store);
        });

        let base_text = "    println!(\"hello\");\n";
        let buffer_text = "      println!(\"hello\");  \n";
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            buffer_text.to_string(),
        );
        let buffer_snapshot = buffer.snapshot();
        let diff = cx.new(|cx| BufferDiff::new(&buffer_snapshot, None, None, cx));

        let changed_events = Arc::new(std::sync::Mutex::new(Vec::<DiffChanged>::new()));
        diff.update(cx, |_, cx| {
            let changed_events = changed_events.clone();
            cx.subscribe(&diff, move |_, _, event, _| {
                if let BufferDiffEvent::DiffChanged(changed) = event {
                    changed_events.lock().unwrap().push(changed.clone());
                }
            })
            .detach();
        });

        diff.update(cx, |diff, cx| {
            diff.set_base_text(Some(Arc::from(base_text)), buffer_snapshot.clone(), cx)
        })
        .await;
        cx.run_until_parked();
        assert_eq!(
            diff.read_with(cx, |diff, cx| diff.snapshot(cx).hunks(&buffer_snapshot).count()),
            1
        );

        changed_events.lock().unwrap().clear();

        // Switching to TrimWhitespace reuses raw hunks and still fires DiffChanged for filtered hunks.
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"whitespace_diff_mode": "trim_whitespace"}"#, cx)
                    .unwrap();
            });
        });
        diff.update(cx, |diff, cx| {
            diff.recalculate_diff_sync(&buffer_snapshot, cx);
        });
        cx.run_until_parked();

        {
            let events = changed_events.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert!(events[0].changed_range.is_some());
            assert!(events[0].base_text_changed_range.is_some());
        }
        let snapshot = diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        assert_eq!(snapshot.hunks(&buffer_snapshot).count(), 1);
        assert_eq!(
            snapshot.hunks_for_whitespace(&buffer_snapshot, true).count(),
            0
        );

        // Switching back to None reuses raw hunks again and fires DiffChanged so diff views restore excerpts.
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"whitespace_diff_mode": "none"}"#, cx)
                    .unwrap();
            });
        });
        diff.update(cx, |diff, cx| {
            diff.recalculate_diff_sync(&buffer_snapshot, cx);
        });
        cx.run_until_parked();

        {
            let events = changed_events.lock().unwrap();
            assert_eq!(events.len(), 2);
            assert!(events[1].changed_range.is_some());
            assert!(events[1].base_text_changed_range.is_some());
        }
        let snapshot = diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        assert_eq!(
            snapshot.hunks_for_whitespace(&buffer_snapshot, true).count(),
            1
        );

        // Toggling word_diff_enabled invalidates cached hunks and updates word diffs.
        let word_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(2).unwrap(),
            "let count = 2;\n".to_string(),
        );
        let word_snapshot = word_buffer.snapshot();
        let word_diff = cx.new(|cx| BufferDiff::new(&word_snapshot, None, None, cx));
        let word_events = Arc::new(std::sync::Mutex::new(Vec::<DiffChanged>::new()));
        word_diff.update(cx, |_, cx| {
            let word_events = word_events.clone();
            cx.subscribe(&word_diff, move |_, _, event, _| {
                if let BufferDiffEvent::DiffChanged(changed) = event {
                    word_events.lock().unwrap().push(changed.clone());
                }
            })
            .detach();
        });
        word_diff
            .update(cx, |diff, cx| {
                diff.set_base_text(Some(Arc::from("let count = 1;\n")), word_snapshot.clone(), cx)
            })
            .await;
        cx.run_until_parked();
        assert_eq!(
            word_diff
                .read_with(cx, |diff, cx| diff
                    .snapshot(cx)
                    .hunks(&word_snapshot)
                    .next()
                    .unwrap()
                    .buffer_word_diffs)
                .len(),
            1
        );

        word_events.lock().unwrap().clear();
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"word_diff_enabled": false}"#, cx)
                    .unwrap();
            });
        });
        word_diff.update(cx, |diff, cx| {
            diff.recalculate_diff_sync(&word_snapshot, cx);
        });
        cx.run_until_parked();
        {
            let events = word_events.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert!(events[0].changed_range.is_some());
            assert!(events[0].base_text_changed_range.is_some());
        }
        assert!(
            word_diff
                .read_with(cx, |diff, cx| diff
                    .snapshot(cx)
                    .hunks(&word_snapshot)
                    .next()
                    .unwrap()
                    .buffer_word_diffs)
                .is_empty()
        );
    }

    #[gpui::test]
    async fn test_ignore_whitespace_and_empty_lines_token_insert_delete_and_alignment(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::BorrowAppContext as _;
        use settings::SettingsStore;

        cx.update(|cx| {
            let store = SettingsStore::new(cx, &settings::default_settings());
            cx.set_global(store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(
                        r#"{"whitespace_diff_mode": "ignore_whitespace_and_empty_lines"}"#,
                        cx,
                    )
                    .unwrap();
            });
        });

        // Pure token insertion and deletion on line 5 must stay strictly 5..6 -> 5..6.
        let base_lines = "\
line0();
line1();
line2();
line3();
line4();
let x = foo(a);
line6();
line7();
";
        let inserted_token_lines = "\
line0();
line1();
line2();
line3();
line4();
let x = foo(a, b);
line6();
line7();
";
        let insert_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            inserted_token_lines.to_string(),
        );
        let insert_snapshot = insert_buffer.snapshot();
        let insert_diff =
            cx.new(|cx| BufferDiff::new_with_base_text(base_lines, &insert_snapshot, cx));
        let insert_hunks: Vec<_> = insert_diff
            .read_with(cx, |diff, cx| {
                diff.snapshot(cx)
                    .hunks_for_whitespace(&insert_snapshot, true)
                    .collect()
            });
        assert_eq!(insert_hunks.len(), 1);
        assert_eq!(
            insert_hunks[0].buffer_range.to_point(&insert_snapshot),
            Point::new(5, 0)..Point::new(6, 0)
        );
        let base_rope = Rope::from(base_lines);
        assert_eq!(
            base_rope.offset_to_point(insert_hunks[0].diff_base_byte_range.start)
                ..base_rope.offset_to_point(insert_hunks[0].diff_base_byte_range.end),
            Point::new(5, 0)..Point::new(6, 0)
        );

        let deleted_token_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(2).unwrap(),
            base_lines.to_string(),
        );
        let deleted_token_snapshot = deleted_token_buffer.snapshot();
        let deleted_token_diff = cx.new(|cx| {
            BufferDiff::new_with_base_text(inserted_token_lines, &deleted_token_snapshot, cx)
        });
        let delete_hunks: Vec<_> = deleted_token_diff.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .hunks_for_whitespace(&deleted_token_snapshot, true)
                .collect()
        });
        assert_eq!(delete_hunks.len(), 1);
        assert_eq!(
            delete_hunks[0]
                .buffer_range
                .to_point(&deleted_token_snapshot),
            Point::new(5, 0)..Point::new(6, 0)
        );

        // Visible pure insertion and deletion immediately above a hidden wrap stay separate in alignment.
        let before_insert = "f(a, b);\nend();\n";
        let after_insert = "check();\nf(\n  a, b\n);\nend();\n";
        let insert_above_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(3).unwrap(),
            after_insert.to_string(),
        );
        let insert_above_snapshot = insert_above_buffer.snapshot();
        let insert_above_diff = cx.new(|cx| {
            BufferDiff::new_with_base_text(before_insert, &insert_above_snapshot, cx)
        });
        let diff_snapshot = insert_above_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        let edits = diff_snapshot
            .patch_for_buffer_range(Point::new(0, 0)..=Point::new(5, 0), &insert_above_snapshot);
        assert_eq!(edits.edits().len(), 2);
        assert_eq!(
            diff_snapshot.buffer_point_to_base_text_range(Point::new(0, 0), &insert_above_snapshot),
            Point::new(0, 0)..Point::new(0, 0)
        );

        // Hidden wrap with changed leading indentation (spaces and tabs) stays separate too.
        for indented_after in [
            "check();\n  f(\n  a, b\n);\nend();\n",
            "check();\n\tf(\n\t\ta, b\n\t);\nend();\n",
        ] {
            let indented_buffer = Buffer::new(
                ReplicaId::LOCAL,
                BufferId::new(11).unwrap(),
                indented_after.to_string(),
            );
            let indented_snapshot = indented_buffer.snapshot();
            let indented_diff = cx.new(|cx| {
                BufferDiff::new_with_base_text(before_insert, &indented_snapshot, cx)
            });
            let indented_diff_snapshot = indented_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
            let indented_edits = indented_diff_snapshot.patch_for_buffer_range(
                Point::new(0, 0)..=Point::new(5, 0),
                &indented_snapshot,
            );
            assert_eq!(indented_edits.edits().len(), 2);
            let base_edits = indented_diff_snapshot.patch_for_base_text_range(
                Point::new(0, 0)..=Point::new(2, 0),
                &indented_snapshot,
            );
            assert_eq!(base_edits.edits().len(), 2);
        }

        // Hidden blank line below a visible multi-row replacement stays separate too.
        let before_blank_below = "a();\nb();\nend();\n";
        let after_blank_below = "ab();\n\nend();\n";
        let blank_below_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(12).unwrap(),
            after_blank_below.to_string(),
        );
        let blank_below_snapshot = blank_below_buffer.snapshot();
        let blank_below_diff = cx.new(|cx| {
            BufferDiff::new_with_base_text(before_blank_below, &blank_below_snapshot, cx)
        });
        let blank_below_snap = blank_below_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        assert_eq!(
            blank_below_snap
                .patch_for_buffer_range(
                    Point::new(0, 0)..=Point::new(3, 0),
                    &blank_below_snapshot,
                )
                .edits()
                .len(),
            2
        );
        assert_eq!(
            blank_below_snap
                .patch_for_base_text_range(
                    Point::new(0, 0)..=Point::new(3, 0),
                    &blank_below_snapshot,
                )
                .edits()
                .len(),
            2
        );

        let before_delete = "check();\nf(a, b);\nend();\n";
        let after_delete = "f(\n  a, b\n);\nend();\n";
        let delete_above_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(4).unwrap(),
            after_delete.to_string(),
        );
        let delete_above_snapshot = delete_above_buffer.snapshot();
        let delete_above_diff = cx.new(|cx| {
            BufferDiff::new_with_base_text(before_delete, &delete_above_snapshot, cx)
        });
        let delete_snapshot = delete_above_diff.read_with(cx, |diff, cx| diff.snapshot(cx));
        let delete_edits = delete_snapshot
            .patch_for_base_text_range(Point::new(0, 0)..=Point::new(3, 0), &delete_above_snapshot);
        assert_eq!(delete_edits.edits().len(), 2);

        // Touching non-empty hunk and pure-deletion hunk separated by a hidden blank line stay independent.
        let head = "foo(1)\n\nlet b = 2;\nc = 3;\n";
        let worktree = "bar(1)\nc = 3;\n";
        let touching_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(5).unwrap(),
            worktree.to_string(),
        );
        let touching_snapshot = touching_buffer.snapshot();
        let unstaged =
            cx.new(|cx| BufferDiff::new_with_base_text(head, &touching_snapshot, cx));
        let uncommitted = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(head, &touching_snapshot, cx);
            diff.set_secondary_diff(unstaged.clone());
            diff
        });
        let unstaged_snap = unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
        let uncommitted_snap = uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
        let visible_hunks: Vec<_> = uncommitted_snap
            .hunks_for_whitespace(&touching_snapshot, true)
            .collect();
        assert_eq!(visible_hunks.len(), 2);
        assert_eq!(visible_hunks[0].diff_base_byte_range, 0..7);
        assert_eq!(visible_hunks[1].diff_base_byte_range, 8..19);
        assert_eq!(
            visible_hunks[0].secondary_status,
            DiffHunkSecondaryStatus::HasSecondaryHunk
        );
        assert_eq!(
            visible_hunks[1].secondary_status,
            DiffHunkSecondaryStatus::HasSecondaryHunk
        );

        // Once Hunk 0 is staged (leaving only Hunk 1 in unstaged), secondary statuses stay exact.
        let staged_hunk0_index = "bar(1)\n\nlet b = 2;\nc = 3;\n";
        let unstaged_after_0 = cx.new(|cx| {
            BufferDiff::new_with_base_text(staged_hunk0_index, &touching_snapshot, cx)
        });
        let uncommitted_after_0 = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(head, &touching_snapshot, cx);
            diff.set_secondary_diff(unstaged_after_0.clone());
            diff
        });
        let unstaged_after_0_snap = unstaged_after_0.read_with(cx, |diff, cx| diff.snapshot(cx));
        let uncommitted_after_0_snap =
            uncommitted_after_0.read_with(cx, |diff, cx| diff.snapshot(cx));
        let after_0_hunks: Vec<_> = uncommitted_after_0_snap
            .hunks_for_whitespace(&touching_snapshot, true)
            .collect();
        assert_eq!(after_0_hunks.len(), 2);
        assert_eq!(
            after_0_hunks[0].secondary_status,
            DiffHunkSecondaryStatus::NoSecondaryHunk
        );
        assert_eq!(
            after_0_hunks[1].secondary_status,
            DiffHunkSecondaryStatus::HasSecondaryHunk
        );

        fn apply_index_edits(text: &str, edits: &[(Range<usize>, Arc<str>)]) -> String {
            let mut out = text.to_string();
            for (range, replacement) in edits.iter().rev() {
                out.replace_range(range.clone(), replacement);
            }
            out
        }

        // Unstaging Hunk 0 must preserve the hidden deleted blank line in the index.
        let (unstage_deleted_blank_edits, _) = uncommitted_after_0_snap
            .compute_uncommitted_index_edits_for_whitespace(
                &unstaged_after_0_snap,
                false,
                &after_0_hunks[0..1],
                &touching_snapshot,
                true,
                true,
            );
        assert_eq!(
            apply_index_edits(staged_hunk0_index, &unstage_deleted_blank_edits.unwrap()),
            head
        );

        // Unstaging Hunk 0 must also preserve row 0's newline when worktree added a hidden blank line.
        let added_blank_head = "foo(1)\nlet b = 2;\nc = 3;\n";
        let added_blank_index = "bar(1)\nlet b = 2;\nc = 3;\n";
        let added_blank_worktree = "bar(1)\n\nlet b = 2;\nc = 3;\n";
        let added_blank_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(13).unwrap(),
            added_blank_worktree.to_string(),
        );
        let added_blank_snapshot = added_blank_buffer.snapshot();
        let added_blank_unstaged = cx.new(|cx| {
            BufferDiff::new_with_base_text(added_blank_index, &added_blank_snapshot, cx)
        });
        let added_blank_uncommitted = cx.new(|cx| {
            let mut diff =
                BufferDiff::new_with_base_text(added_blank_head, &added_blank_snapshot, cx);
            diff.set_secondary_diff(added_blank_unstaged.clone());
            diff
        });
        let added_blank_unstaged_snap =
            added_blank_unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
        let added_blank_uncommitted_snap =
            added_blank_uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
        let added_blank_hunks: Vec<_> = added_blank_uncommitted_snap
            .hunks_for_whitespace(&added_blank_snapshot, true)
            .collect();
        let (unstage_added_blank_edits, _) = added_blank_uncommitted_snap
            .compute_uncommitted_index_edits_for_whitespace(
                &added_blank_unstaged_snap,
                false,
                &added_blank_hunks[0..1],
                &added_blank_snapshot,
                true,
                true,
            );
        assert_eq!(
            apply_index_edits(added_blank_index, &unstage_added_blank_edits.unwrap()),
            added_blank_head
        );

        // Base text projection for Hunk 0 (0..7) must not pull in Hunk 1 (8..19).
        assert_eq!(
            unstaged_snap.base_text_range_for_buffer_range_for_whitespace(
                visible_hunks[0].buffer_range.clone(),
                &touching_snapshot,
                true,
            ),
            0..7
        );
        // Base text projection for Hunk 1 (7..7) must not pull in Hunk 0 (0..7).
        assert_eq!(
            unstaged_snap.base_text_range_for_buffer_range_for_whitespace(
                visible_hunks[1].buffer_range.clone(),
                &touching_snapshot,
                true,
            ),
            8..19
        );
        // Stage Hunk 0 only.
        let (edits_0, _) = uncommitted_snap.compute_uncommitted_index_edits_for_whitespace(
            &unstaged_snap,
            true,
            &visible_hunks[0..1],
            &touching_snapshot,
            true,
            true,
        );
        assert_eq!(edits_0.unwrap(), vec![(0..7, Arc::from("bar(1)\n"))]);

        // Stage Hunk 1 only.
        let (edits_1, _) = uncommitted_snap.compute_uncommitted_index_edits_for_whitespace(
            &unstaged_snap,
            true,
            &visible_hunks[1..2],
            &touching_snapshot,
            true,
            true,
        );
        assert_eq!(edits_1.unwrap(), vec![(8..19, Arc::from(""))]);

        // Whole-file mark_all_hunks_pending and suppress_all_hunks_pending mark narrowed whitespace hunks too.
        let case10_head = "fn process() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n";
        let case10_worktree =
            "fn process() {\n        let a = 1;\n        let b = 20;\n        let c = 3;\n}\n";
        let case10_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(6).unwrap(),
            case10_worktree.to_string(),
        );
        let case10_snapshot = case10_buffer.snapshot();
        let case10_unstaged =
            cx.new(|cx| BufferDiff::new_with_base_text(case10_head, &case10_snapshot, cx));
        let case10_uncommitted = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(case10_head, &case10_snapshot, cx);
            diff.set_secondary_diff(case10_unstaged.clone());
            diff
        });
        case10_uncommitted.update(cx, |diff, cx| {
            diff.mark_all_hunks_pending(true, &case10_snapshot, cx);
        });
        let narrowed = case10_uncommitted.read_with(cx, |diff, cx| {
            diff.snapshot(cx)
                .hunks_for_whitespace(&case10_snapshot, true)
                .next()
                .unwrap()
        });
        assert_eq!(
            narrowed.secondary_status,
            DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
        );
        case10_unstaged.update(cx, |diff, cx| {
            diff.suppress_all_hunks_pending(&case10_snapshot, cx);
        });
        assert_eq!(
            case10_unstaged.read_with(cx, |diff, cx| {
                diff.snapshot(cx)
                    .hunks_for_whitespace(&case10_snapshot, true)
                    .count()
            }),
            0
        );
    }

    #[gpui::test]
    async fn test_ignore_whitespace_leading_touching_pending_and_eof_monotonicity(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::BorrowAppContext as _;
        use settings::SettingsStore;

        fn apply_index_edits(text: &str, edits: &[(Range<usize>, Arc<str>)]) -> String {
            let mut out = text.to_string();
            for (range, replacement) in edits.iter().rev() {
                out.replace_range(range.clone(), replacement);
            }
            out
        }

        cx.update(|cx| {
            let store = SettingsStore::new(cx, &settings::default_settings());
            cx.set_global(store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(
                        r#"{"whitespace_diff_mode": "ignore_whitespace_and_empty_lines"}"#,
                        cx,
                    )
                    .unwrap();
            });
        });

        // Leading pure-deletion hunk (0..0) touching visible hunk (0..13).
        let head = "let a = 1;\n\nprefix(foo);\nc = 3;\n";
        let worktree = "prefix(bar);\nc = 3;\n";
        let buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            worktree.to_string(),
        );
        let snapshot = buffer.snapshot();
        let unstaged = cx.new(|cx| BufferDiff::new_with_base_text(head, &snapshot, cx));
        let uncommitted = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(head, &snapshot, cx);
            diff.set_secondary_diff(unstaged.clone());
            diff
        });
        let unstaged_snap = unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
        let uncommitted_snap = uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
        let visible_hunks: Vec<_> = uncommitted_snap
            .hunks_for_whitespace(&snapshot, true)
            .collect();
        assert_eq!(visible_hunks.len(), 2);
        assert_eq!(visible_hunks[0].buffer_range.to_offset(&snapshot), 0..0);
        assert_eq!(visible_hunks[0].diff_base_byte_range, 0..11);
        assert_eq!(
            visible_hunks[0].secondary_status,
            DiffHunkSecondaryStatus::HasSecondaryHunk
        );
        assert_eq!(visible_hunks[1].buffer_range.to_offset(&snapshot), 0..13);
        assert_eq!(visible_hunks[1].diff_base_byte_range, 12..25);
        assert_eq!(
            visible_hunks[1].secondary_status,
            DiffHunkSecondaryStatus::HasSecondaryHunk
        );

        let (stage_0, _) = uncommitted_snap.compute_uncommitted_index_edits_for_whitespace(
            &unstaged_snap,
            true,
            &visible_hunks[0..1],
            &snapshot,
            true,
            true,
        );
        let staged_0_index = apply_index_edits(head, &stage_0.unwrap());
        assert_eq!(staged_0_index, "\nprefix(foo);\nc = 3;\n");

        // Unstaging Hunk 0 from `staged_0_index` must reconstruct HEAD without duplicating `\n`.
        let unstaged_after_0 =
            cx.new(|cx| BufferDiff::new_with_base_text(&staged_0_index, &snapshot, cx));
        let uncommitted_after_0 = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(head, &snapshot, cx);
            diff.set_secondary_diff(unstaged_after_0.clone());
            diff
        });
        let unstaged_after_0_snap = unstaged_after_0.read_with(cx, |diff, cx| diff.snapshot(cx));
        let uncommitted_after_0_snap =
            uncommitted_after_0.read_with(cx, |diff, cx| diff.snapshot(cx));
        let after_0_hunks: Vec<_> = uncommitted_after_0_snap
            .hunks_for_whitespace(&snapshot, true)
            .collect();
        assert_eq!(
            after_0_hunks[0].secondary_status,
            DiffHunkSecondaryStatus::NoSecondaryHunk
        );
        assert_eq!(
            after_0_hunks[1].secondary_status,
            DiffHunkSecondaryStatus::HasSecondaryHunk
        );
        let (unstage_0, _) = uncommitted_after_0_snap
            .compute_uncommitted_index_edits_for_whitespace(
                &unstaged_after_0_snap,
                false,
                &after_0_hunks[0..1],
                &snapshot,
                true,
                true,
            );
        assert_eq!(
            apply_index_edits(&staged_0_index, &unstage_0.unwrap()),
            head
        );

        let (stage_1, _) = uncommitted_snap.compute_uncommitted_index_edits_for_whitespace(
            &unstaged_snap,
            true,
            &visible_hunks[1..2],
            &snapshot,
            true,
            true,
        );
        assert_eq!(
            apply_index_edits(head, &stage_1.unwrap()),
            "let a = 1;\n\nprefix(bar);\nc = 3;\n"
        );

        // `set_pending_hunks` must not evict non-overlapping adjacent touching pending hunks.
        for order in [&[0usize, 1usize][..], &[1, 0]] {
            let mut snapshot_copy = uncommitted_snap.clone();
            for &index in order {
                let hunk = &visible_hunks[index];
                let (_, pending) = snapshot_copy.compute_uncommitted_index_edits_for_whitespace(
                    &unstaged_snap,
                    true,
                    std::slice::from_ref(hunk),
                    &snapshot,
                    true,
                    true,
                );
                snapshot_copy = uncommitted.update(cx, |diff, cx| {
                    diff.set_pending_hunks(&pending, &snapshot, cx);
                    diff.snapshot(cx)
                });
            }
            let pending_hunks: Vec<_> = snapshot_copy.hunks_for_whitespace(&snapshot, true).collect();
            assert_eq!(
                pending_hunks[0].secondary_status,
                DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
            );
            assert_eq!(
                pending_hunks[1].secondary_status,
                DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
            );
        }

        // Same `set_pending_hunks` non-eviction guarantee for trailing pure deletion (7..7 after 0..7).
        let trailing_head = "foo(1)\n\nlet b = 2;\nc = 3;\n";
        let trailing_worktree = "bar(1)\nc = 3;\n";
        let trailing_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(2).unwrap(),
            trailing_worktree.to_string(),
        );
        let trailing_snapshot = trailing_buffer.snapshot();
        let trailing_unstaged =
            cx.new(|cx| BufferDiff::new_with_base_text(trailing_head, &trailing_snapshot, cx));
        let trailing_uncommitted = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(trailing_head, &trailing_snapshot, cx);
            diff.set_secondary_diff(trailing_unstaged.clone());
            diff
        });
        let trailing_unstaged_snap = trailing_unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
        let trailing_uncommitted_snap =
            trailing_uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
        let trailing_hunks: Vec<_> = trailing_uncommitted_snap
            .hunks_for_whitespace(&trailing_snapshot, true)
            .collect();
        for order in [&[0usize, 1usize][..], &[1, 0]] {
            let mut snapshot_copy = trailing_uncommitted_snap.clone();
            for &index in order {
                let hunk = &trailing_hunks[index];
                let (_, pending) = snapshot_copy.compute_uncommitted_index_edits_for_whitespace(
                    &trailing_unstaged_snap,
                    true,
                    std::slice::from_ref(hunk),
                    &trailing_snapshot,
                    true,
                    true,
                );
                snapshot_copy = trailing_uncommitted.update(cx, |diff, cx| {
                    diff.set_pending_hunks(&pending, &trailing_snapshot, cx);
                    diff.snapshot(cx)
                });
            }
            let pending_hunks: Vec<_> = snapshot_copy
                .hunks_for_whitespace(&trailing_snapshot, true)
                .collect();
            assert_eq!(
                pending_hunks[0].secondary_status,
                DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
            );
            assert_eq!(
                pending_hunks[1].secondary_status,
                DiffHunkSecondaryStatus::SecondaryHunkRemovalPending
            );
        }

        // Unstaging a pure deletion over a hidden blank-line deletion in `unstaged` must keep `\n`.
        let hidden_head = "let a = 1;\n\nlet b = 2;\nc = 3;\n";
        let hidden_index = "let a = 1;\n\nc = 3;\n";
        let hidden_worktree = "let a = 1;\nc = 3;\n";
        let hidden_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(3).unwrap(),
            hidden_worktree.to_string(),
        );
        let hidden_snapshot = hidden_buffer.snapshot();
        let hidden_unstaged =
            cx.new(|cx| BufferDiff::new_with_base_text(hidden_index, &hidden_snapshot, cx));
        let hidden_uncommitted = cx.new(|cx| {
            let mut diff = BufferDiff::new_with_base_text(hidden_head, &hidden_snapshot, cx);
            diff.set_secondary_diff(hidden_unstaged.clone());
            diff
        });
        let hidden_unstaged_snap = hidden_unstaged.read_with(cx, |diff, cx| diff.snapshot(cx));
        let hidden_uncommitted_snap =
            hidden_uncommitted.read_with(cx, |diff, cx| diff.snapshot(cx));
        let hidden_hunks: Vec<_> = hidden_uncommitted_snap
            .hunks_for_whitespace(&hidden_snapshot, true)
            .collect();
        assert_eq!(hidden_hunks.len(), 1);
        let (unstage_hidden_edits, _) = hidden_uncommitted_snap
            .compute_uncommitted_index_edits_for_whitespace(
                &hidden_unstaged_snap,
                false,
                &hidden_hunks,
                &hidden_snapshot,
                true,
                true,
            );
        assert_eq!(
            apply_index_edits(hidden_index, &unstage_hidden_edits.unwrap()),
            hidden_head
        );

        // `IgnoreWhitespace` must stay monotonic vs `TrimWhitespace` on EOF trailing newline only.
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"whitespace_diff_mode": "ignore_whitespace"}"#, cx)
                    .unwrap();
            });
        });
        let eof_buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(4).unwrap(),
            "let a = 1;\n".to_string(),
        );
        let eof_snapshot = eof_buffer.snapshot();
        let eof_diff =
            cx.new(|cx| BufferDiff::new_with_base_text("let a = 1;", &eof_snapshot, cx));
        assert_eq!(
            eof_diff.read_with(cx, |diff, cx| diff
                .snapshot(cx)
                .hunks_for_whitespace(&eof_snapshot, true)
                .count()),
            0
        );
    }

    #[gpui::test(iterations = 100)]
    async fn test_patch_for_range_ignore_whitespace_random(
        cx: &mut TestAppContext,
        mut rng: StdRng,
    ) {
        use gpui::BorrowAppContext as _;
        use settings::SettingsStore;

        fn gen_line(rng: &mut StdRng) -> String {
            match rng.random_range(0..5) {
                0 => "\n".to_owned(),
                1 => {
                    let c = rng.random_range('a'..='z');
                    format!("    f({c});\n")
                }
                2 => {
                    let c = rng.random_range('a'..='z');
                    format!("  f(\n    {c}\n  );\n")
                }
                _ => {
                    let c = rng.random_range('A'..='Z');
                    format!("{c}{c}{c}();\n")
                }
            }
        }

        fn gen_text(rng: &mut StdRng, line_count: usize) -> String {
            (0..line_count).map(|_| gen_line(rng)).collect()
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

        cx.update(|cx| {
            let store = SettingsStore::new(cx, &settings::default_settings());
            cx.set_global(store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(
                        r#"{"whitespace_diff_mode": "ignore_whitespace_and_empty_lines"}"#,
                        cx,
                    )
                    .unwrap();
            });
        });

        let rng = &mut rng;
        let base_line_count = rng.random_range(4..14);
        let base_text = gen_text(rng, base_line_count);
        let initial_line_count = rng.random_range(4..14);
        let initial_buffer_text = gen_text(rng, initial_line_count);
        let mut buffer = Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(1).unwrap(),
            initial_buffer_text.clone(),
        );
        let initial_snapshot = buffer.snapshot();
        let diff_entity =
            cx.new(|cx| BufferDiff::new_with_base_text(&base_text, &initial_snapshot, cx));
        let diff = diff_entity.read_with(cx, |diff, cx| diff.snapshot(cx));

        for _ in 0..rng.random_range(1..=4) {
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
                    let added_line_count = rng.random_range(0..=2);
                    gen_text(rng, added_line_count)
                };
                buffer.edit([(start..end, new_text)]);
            }
        }

        let buffer_snapshot = buffer.snapshot();
        let buffer_text = buffer_snapshot.text();
        let buffer_lines: Vec<&str> = buffer_text.lines().collect();
        let base_lines: Vec<&str> = base_text.lines().collect();

        for _ in 0..10 {
            let range = random_range_in_text(rng, &buffer_lines);
            let optimized_patch = diff.patch_for_buffer_range(range.clone(), &buffer_snapshot);
            let naive_patch = diff.patch_for_buffer_range_naive(&buffer_snapshot);
            for point in points_in_range(&range, &buffer_lines) {
                assert_eq!(
                    optimized_patch.edit_for_old_position(point),
                    naive_patch.edit_for_old_position(point),
                    "whitespace patch_for_buffer_range mismatch at {point:?} in {range:?}\nbase={base_text:?}\ninit={initial_buffer_text:?}\ncurr={buffer_text:?}"
                );
            }
        }

        for _ in 0..10 {
            let range = random_range_in_text(rng, &base_lines);
            let optimized_patch = diff.patch_for_base_text_range(range.clone(), &buffer_snapshot);
            let naive_patch = diff.patch_for_base_text_range_naive(&buffer_snapshot);
            for point in points_in_range(&range, &base_lines) {
                let alignment_points: Vec<_> = diff
                    .active_alignment_hunks(true)
                    .iter()
                    .map(|hunk| {
                        (
                            diff.base_text().offset_to_point(hunk.diff_base_byte_range.start)
                                ..diff.base_text().offset_to_point(hunk.diff_base_byte_range.end),
                            hunk.buffer_range.to_point(diff.original_buffer_snapshot()),
                        )
                    })
                    .collect();
                assert_eq!(
                    optimized_patch.edit_for_old_position(point),
                    naive_patch.edit_for_old_position(point),
                    "whitespace patch_for_base_text_range mismatch at {point:?} in {range:?}\nbase={base_text:?}\ninit={initial_buffer_text:?}\ncurr={buffer_text:?}\nalign={alignment_points:?}\nopt={:?}\nnaive={:?}",
                    optimized_patch.edits(),
                    naive_patch.edits(),
                );
            }
        }
    }
}
