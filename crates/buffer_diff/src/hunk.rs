use crate::row_alignment;
use language::{DiffOptions, language_settings::WhitespaceDiffMode, word_diff_ranges};
use rope::Rope;
use std::{cmp::Ordering, ops::Range};
use sum_tree::SumTree;
use text::{Anchor, Point, ToOffset as _, ToPoint as _};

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
pub(crate) struct InternalDiffHunk {
    pub(crate) buffer_range: Range<Anchor>,
    pub(crate) diff_base_byte_range: Range<usize>,
    pub(crate) diff_base_point_range: Range<Point>,
    pub(crate) base_word_diffs: Vec<Range<usize>>,
    pub(crate) buffer_word_diffs: Vec<Range<Anchor>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingHunk {
    pub(crate) buffer_range: Range<Anchor>,
    pub(crate) diff_base_byte_range: Range<usize>,
    pub(crate) buffer_version: clock::Global,
    pub(crate) sense: PendingSense,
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
    pub(crate) buffer_range: Range<Anchor>,
    pub(crate) diff_base_byte_range: Range<usize>,
    pub(crate) added_rows: u32,
    pub(crate) removed_rows: u32,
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

pub const MAX_WORD_DIFF_LINE_COUNT: usize = 5;

/// Whether a selection or pending change acts on a hunk. Unlike the hunk queries, which also return
/// hunks that touch the range, a range that only ends where the other starts does not overlap it,
/// so an action never reaches a neighboring hunk. An empty range overlaps a non-empty one only
/// strictly inside it, and two empty ranges overlap only at the same position.
pub(crate) fn ranges_overlap<T: Ord>(first: &Range<T>, second: &Range<T>) -> bool {
    if first.is_empty() && second.is_empty() {
        first.start == second.start
    } else if first.is_empty() {
        second.start < first.start && first.start < second.end
    } else if second.is_empty() {
        first.start < second.start && second.start < first.end
    } else {
        first.start < second.end && second.start < first.end
    }
}

/// The settings a diff is computed with besides its two texts. A view that
/// follows settings recalculates its diffs when these change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffSettings {
    pub whitespace_diff_mode: WhitespaceDiffMode,
    pub word_diff_enabled: bool,
}

pub(crate) struct ResolvedDiffOptions {
    pub(crate) settings: DiffSettings,
    pub(crate) language_scope: Option<language::LanguageScope>,
}

impl ResolvedDiffOptions {
    pub(crate) fn with_whitespace_diff_mode(
        &self,
        whitespace_diff_mode: WhitespaceDiffMode,
    ) -> Self {
        Self {
            settings: DiffSettings {
                whitespace_diff_mode,
                ..self.settings
            },
            language_scope: self.language_scope.clone(),
        }
    }

    /// Word diffs follow the hunks' whitespace mode, so a hunk never
    /// highlights a word change its mode ignores.
    pub(crate) fn word_diff_options(&self) -> Option<DiffOptions> {
        self.settings.word_diff_enabled.then(|| DiffOptions {
            language_scope: self.language_scope.clone(),
            max_word_diff_line_count: MAX_WORD_DIFF_LINE_COUNT,
            whitespace_diff_mode: self.settings.whitespace_diff_mode,
            ..Default::default()
        })
    }
}

pub(crate) fn build_internal_hunk(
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

pub(crate) struct HunkSink<'a> {
    diff_base_rope: &'a Rope,
    buffer: &'a text::BufferSnapshot,
    diff_options: Option<&'a DiffOptions>,
    old_line_offsets: Vec<usize>,
    hunks: Vec<InternalDiffHunk>,
}

impl<'a> HunkSink<'a> {
    pub(crate) fn new(
        diff_base: &'a str,
        diff_base_rope: &'a Rope,
        buffer: &'a text::BufferSnapshot,
        diff_options: Option<&'a DiffOptions>,
    ) -> Self {
        let old_line_offsets = row_alignment::line_offsets(diff_base);
        Self {
            diff_base_rope,
            buffer,
            diff_options,
            old_line_offsets,
            hunks: Vec::new(),
        }
    }
}

impl HunkSink<'_> {
    pub(crate) fn process_change(&mut self, before: Range<u32>, after: Range<u32>) {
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

    pub(crate) fn finish(self) -> Vec<InternalDiffHunk> {
        self.hunks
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

/// What the modules below `buffer_diff.rs` read from one view of a diff
/// snapshot, so they never name the snapshot or reach its private fields.
#[derive(Clone, Copy)]
pub(crate) struct ViewParts<'a> {
    pub(crate) mode: WhitespaceDiffMode,
    pub(crate) base_text: &'a language::BufferSnapshot,
    pub(crate) base_text_exists: bool,
    /// The buffer as it was when the hunks were computed.
    pub(crate) diffed_buffer: &'a text::BufferSnapshot,
    pub(crate) exact_hunks: &'a SumTree<InternalDiffHunk>,
    pub(crate) visible_hunks: &'a SumTree<InternalDiffHunk>,
    pub(crate) alignment_hunks: &'a SumTree<InternalDiffHunk>,
    /// The blocks whose rows break between different tokens on each side, or `None` without a
    /// whitespace mode.
    pub(crate) regrouped_hunks: Option<&'a SumTree<InternalDiffHunk>>,
}
