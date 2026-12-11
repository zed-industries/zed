#[cfg(debug_assertions)]
use super::debug_assert_index_edits_disjoint;
use super::{
    BufferDiffSnapshot, DiffHunk, DiffHunkSummary, HunkSink, InternalDiffHunk, PendingHunk,
    PendingSense, ResolvedDiffOptions, build_internal_hunk, push_disjoint_index_edit,
};
use imara_diff::{Algorithm, Diff, IndentHeuristic, IndentLevel, InternedInput, sources::lines};
use language::{
    HORIZONTAL_WHITESPACE, is_horizontal_whitespace, language_settings::WhitespaceDiffMode,
    non_whitespace_tokens, tokenize_with_newlines,
};
use rope::Rope;
use std::{collections::HashSet, ops::Range, sync::Arc};
use sum_tree::SumTree;
use text::{Anchor, Bias, Edit, OffsetRangeExt as _, Patch, Point, ToPoint as _};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WhitespaceDiffFilter {
    /// Ignore whitespace filtering and always use raw diffs (used by regular editors).
    #[default]
    Disabled,
    /// Use the per-file and per-language mode resolved from settings on each `BufferDiff`.
    FollowSettings,
    /// Force a specific mode for the affected diff view, overriding scoped settings.
    Override(WhitespaceDiffMode),
}

impl WhitespaceDiffFilter {
    pub fn from_bool(use_whitespace_diff_mode: bool) -> Self {
        if use_whitespace_diff_mode {
            Self::FollowSettings
        } else {
            Self::Disabled
        }
    }

    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub fn effective_mode(self, settings_mode: WhitespaceDiffMode) -> WhitespaceDiffMode {
        match self {
            Self::Disabled | Self::Override(WhitespaceDiffMode::None) => WhitespaceDiffMode::None,
            Self::FollowSettings => settings_mode,
            Self::Override(mode) => mode,
        }
    }
}

#[derive(Clone)]
pub(super) struct WhitespaceModeDiff {
    pub(super) mode: WhitespaceDiffMode,
    pub(super) whitespace_hunks: SumTree<InternalDiffHunk>,
    pub(super) alignment_hunks: SumTree<InternalDiffHunk>,
}

pub(super) fn base_text_range_for_buffer_range_whitespace(
    snapshot: &BufferDiffSnapshot,
    active_hunks: &SumTree<InternalDiffHunk>,
    alignment_hunks: &SumTree<InternalDiffHunk>,
    range: Range<Anchor>,
    buffer: &text::BufferSnapshot,
) -> Range<usize> {
    if !snapshot.base_text_exists {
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

    for hunk in active_hunks.filter::<_, DiffHunkSummary>(buffer, filter) {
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

    let original_snapshot = snapshot.original_buffer_snapshot();
    let mut edits_since_diff = Patch::new(
        buffer
            .edits_since::<Point>(&snapshot.buffer_snapshot.version)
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

    let original_is_empty = original_start == original_end;

    let start_point = {
        let mut cursor = alignment_hunks.cursor::<DiffHunkSummary>(original_snapshot);
        cursor.seek(&original_snapshot.anchor_before(original_start), Bias::Left);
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

    let base_text = snapshot.base_text();
    let end = base_text.point_to_offset(end_point.min(base_text.max_point()));
    if original_is_empty && zero_width_base_range.is_none() {
        return end..end;
    }
    let start = base_text.point_to_offset(start_point.min(base_text.max_point()));
    start.min(end)..end
}

pub(super) fn push_whitespace_uncommitted_index_edits<'a>(
    uncommitted: &BufferDiffSnapshot,
    unstaged_diff: &BufferDiffSnapshot,
    filter: WhitespaceDiffFilter,
    stage: bool,
    mut hunks_iter: std::iter::Peekable<impl Iterator<Item = &'a DiffHunk>>,
    buffer: &text::BufferSnapshot,
    head_text: &Rope,
    index_text: &Rope,
    version: &clock::Global,
    sense: PendingSense,
    edits: &mut Vec<(Range<usize>, Arc<str>)>,
    pending: &mut Vec<PendingHunk>,
) {
    let unstaged_mode = unstaged_diff.effective_whitespace_diff_mode(filter);
    let mut unstaged_hunk_cursor = unstaged_diff
        .active_hunks_for_mode(unstaged_mode)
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
                let next_hunk_offset_range = merged_hunk.buffer_range.to_offset(buffer);
                if next_hunk_offset_range.end > buffer_offset_range.end {
                    buffer_anchor_range.end = merged_hunk.buffer_range.end;
                    buffer_offset_range.end = next_hunk_offset_range.end;
                }
                head_base_range.start = head_base_range
                    .start
                    .min(merged_hunk.diff_base_byte_range.start);
                head_base_range.end = head_base_range
                    .end
                    .max(merged_hunk.diff_base_byte_range.end);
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
            let widened_head_range = uncommitted
                .base_text_range_for_buffer_range_for_whitespace_filter(
                    buffer_anchor_range.clone(),
                    buffer,
                    filter,
                );
            head_base_range.start = head_base_range.start.min(widened_head_range.start);
            head_base_range.end = head_base_range.end.max(widened_head_range.end);
        }

        let index_byte_range = unstaged_diff
            .base_text_range_for_buffer_range_for_whitespace_filter(
                buffer_anchor_range,
                buffer,
                filter,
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
                    let previous_row_start = index_text.point_to_offset(Point::new(row - 1, 0));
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
                let gap = || {
                    index_text
                        .bytes_in_range(blank_start..index_start)
                        .flatten()
                        .copied()
                };
                let head_end = head_base_range.end.min(head_text.len());
                let head_start = head_base_range.start.min(head_end);
                // The gap's length need not fall on a character boundary in
                // HEAD, so these compare bytes instead of slicing text.
                let head_prefix = head_text
                    .bytes_in_range(head_start.saturating_sub(gap_len)..head_start)
                    .flatten()
                    .copied();
                let head_suffix = head_text
                    .bytes_in_range(head_end..(head_end + gap_len).min(head_text.len()))
                    .flatten()
                    .copied();
                if !head_prefix.eq(gap()) && head_suffix.eq(gap()) {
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

        push_disjoint_index_edit(edits, index_byte_range, replacement_text);
    }

    #[cfg(debug_assertions)]
    debug_assert_index_edits_disjoint(edits);
}

pub(super) fn next_line_char_len(snapshot: &text::BufferSnapshot, point: Point) -> Option<u32> {
    let character = snapshot.chars_at(point).next()?;
    if character == '\n' || character == '\r' {
        None
    } else {
        Some(character.len_utf8() as u32)
    }
}

pub(super) fn prev_alignment_hunk_can_trim(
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

pub(super) fn separate_touching_edits(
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

pub(super) fn push_disjoint_alignment_edit(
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

pub(super) fn ranges_overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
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

pub(super) fn compute_whitespace_and_alignment_hunks(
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
            input.update_before(lines(diff_base).map(|line| {
                line.trim_end_matches('\n')
                    .trim_matches(HORIZONTAL_WHITESPACE)
            }));
            input.update_after(lines(buffer_text.as_str()).map(|line| {
                line.trim_end_matches('\n')
                    .trim_matches(HORIZONTAL_WHITESPACE)
            }));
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
            let bench_start = std::time::Instant::now();
            let result = compute_ignore_whitespace_and_empty_lines_hunks(
                diff_base,
                diff_base_rope,
                &buffer_text,
                buffer,
                diff_options,
            );
            println!("BENCH inner_ms={}", bench_start.elapsed().as_millis());
            result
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
    let mut checked_old: Option<Range<u32>> =
        old_rows.as_ref().map(|range| range.start..range.start);
    let mut checked_new: Option<Range<u32>> =
        new_rows.as_ref().map(|range| range.start..range.start);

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

/// Whether the closure of the seed rows reaches both sides and stays within
/// `last_old` and `last_new`, a pair of row ranges that is its own closure.
fn seed_closure_stays_within(
    old_rows: &Option<Range<u32>>,
    new_rows: &Option<Range<u32>>,
    last_old: &Range<u32>,
    last_new: &Range<u32>,
    old_row_to_new: &[(u32, u32)],
    new_row_to_old: &[(u32, u32)],
) -> bool {
    let contains = |outer: &Range<u32>, inner: &Range<u32>| {
        outer.start <= inner.start && inner.end <= outer.end
    };
    // A one-sided seed reaches the other side only through a matched row.
    let has_matched_row = |rows: &Range<u32>, row_map: &[(u32, u32)]| {
        rows.clone().any(|row| {
            row_map
                .get(row as usize)
                .is_some_and(|(min_row, _)| *min_row != u32::MAX)
        })
    };
    match (old_rows, new_rows) {
        (Some(old_rows), Some(new_rows)) => {
            contains(last_old, old_rows) && contains(last_new, new_rows)
        }
        (Some(old_rows), None) => {
            contains(last_old, old_rows) && has_matched_row(old_rows, old_row_to_new)
        }
        (None, Some(new_rows)) => {
            contains(last_new, new_rows) && has_matched_row(new_rows, new_row_to_old)
        }
        (None, None) => false,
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

    let bench_t = std::time::Instant::now();
    println!(
        "BENCH section tokens_start at_ms={}",
        bench_t.elapsed().as_millis()
    );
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

    println!(
        "BENCH section tokenized at_ms={}",
        bench_t.elapsed().as_millis()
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
                (0..before_tokens.len())
                    .map(|index| (index, index))
                    .collect(),
            )
        } else {
            println!(
                "BENCH section pre_token_diff at_ms={}",
                bench_t.elapsed().as_millis()
            );
            let mut token_input = InternedInput::default();
            token_input.update_before(before_tokens.iter().map(|token| token.text));
            token_input.update_after(after_tokens.iter().map(|token| token.text));
            let token_diff = Diff::compute(Algorithm::Histogram, &token_input);

            println!(
                "BENCH section token_diff_done at_ms={}",
                bench_t.elapsed().as_millis()
            );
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
            // Whether the last visible hunk is its own closure, which holds
            // until it absorbs another hunk.
            let mut last_hunk_is_closure = false;
            let bench_loop = std::time::Instant::now();
            let bench_count = raw_token_hunks.len();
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

                // A reflowed block links all of its rows through matched
                // tokens, so every token edit inside it would expand to the
                // whole block again. When the closure of these rows cannot
                // leave the last hunk, merging it would change nothing.
                if last_hunk_is_closure
                    && let Some((last_old, last_new)) = visible_hunks.last()
                    && seed_closure_stays_within(
                        &old_rows,
                        &new_rows,
                        last_old,
                        last_new,
                        &old_row_to_new,
                        &new_row_to_old,
                    )
                {
                    continue;
                }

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
                last_hunk_is_closure = true;
                while let Some((last_old, last_new)) = visible_hunks.last()
                    && (current_old.start < last_old.end
                        || current_new.start < last_new.end
                        || (current_old.start == last_old.end && current_new.start == last_new.end))
                    && let Some((last_old, last_new)) = visible_hunks.pop()
                {
                    current_old.start = current_old.start.min(last_old.start);
                    current_old.end = current_old.end.max(last_old.end);
                    current_new.start = current_new.start.min(last_new.start);
                    current_new.end = current_new.end.max(last_new.end);
                    last_hunk_is_closure = false;
                }
                visible_hunks.push((current_old, current_new));
            }

            println!(
                "BENCH loop_ms={} token_hunks={}",
                bench_loop.elapsed().as_millis(),
                bench_count
            );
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

    println!(
        "BENCH section rows_done at_ms={}",
        bench_t.elapsed().as_millis()
    );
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

    println!(
        "BENCH section whitespace_tree_done at_ms={}",
        bench_t.elapsed().as_millis()
    );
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

    println!(
        "BENCH section gap_entries_done at_ms={}",
        bench_t.elapsed().as_millis()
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

    println!(
        "BENCH section alignment_tree_done at_ms={}",
        bench_t.elapsed().as_millis()
    );
    (whitespace_tree, alignment_tree)
}
