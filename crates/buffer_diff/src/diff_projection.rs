use crate::hunk::{DiffHunkSummary, InternalDiffHunk, ViewParts, ranges_overlap};
use language::{
    ignore_whitespace_tokens, is_horizontal_whitespace, language_settings::WhitespaceDiffMode,
};
use std::ops::{Range, RangeInclusive};
use text::{Anchor, Bias, Edit, OffsetRangeExt as _, Patch, Point, ToOffset as _, ToPoint as _};

pub(crate) fn base_text_range_for_buffer_range(
    view: ViewParts<'_>,
    range: Range<Anchor>,
    buffer: &text::BufferSnapshot,
) -> Range<usize> {
    if view.mode == WhitespaceDiffMode::None {
        let point_range = range.to_point(buffer);
        let patch = patch_for_buffer_range(view, point_range.start..=point_range.end, buffer);
        let start_point = patch.edit_for_old_position(point_range.start).new.start;
        let end_point = patch.edit_for_old_position(point_range.end).new.end;
        let base_text = view.base_text;
        let start = base_text.point_to_offset(start_point.min(base_text.max_point()));
        let end = base_text.point_to_offset(end_point.min(base_text.max_point()));
        return start.min(end)..end;
    }

    base_text_range_for_buffer_range_whitespace(view, range, buffer)
}

/// The hunk of `view` that holds the removal another diff of this buffer puts at `range`.
///
/// With empty lines ignored, a diff puts removed rows after as many blank rows as its own base text
/// has before them. The diffs against HEAD and the index can therefore put one removal at different
/// rows, but always within one run of blank characters, where no diff has two removals. That holds
/// for the text both were computed from: an edit since then can join two runs.
pub(crate) fn hunk_for_removal<'a>(
    view: ViewParts<'a>,
    range: &Range<Anchor>,
) -> Option<&'a InternalDiffHunk> {
    let buffer = view.diffed_buffer;
    if view.mode != WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines
        || !buffer.can_resolve(&range.start)
        || !buffer.can_resolve(&range.end)
    {
        return None;
    }
    let range = range.to_offset(buffer);
    if !range.is_empty() {
        return None;
    }
    let is_blank = |character: &char| *character == '\n' || is_horizontal_whitespace(*character);
    let blank_start = range.start
        - buffer
            .reversed_chars_at(range.start)
            .take_while(is_blank)
            .count();
    let blank_end = range.end + buffer.chars_at(range.end).take_while(is_blank).count();
    let mut cursor = view.visible_hunks.cursor::<DiffHunkSummary>(buffer);
    cursor.seek(&buffer.anchor_before(blank_start), Bias::Left);
    while let Some(hunk) = cursor.item() {
        let hunk_range = hunk.buffer_range.to_offset(buffer);
        if hunk_range.start > blank_end {
            break;
        }
        if hunk_range.is_empty() && hunk_range.start >= blank_start {
            return Some(hunk);
        }
        cursor.next();
    }
    None
}

fn base_text_range_for_buffer_range_whitespace(
    view: ViewParts<'_>,
    range: Range<Anchor>,
    buffer: &text::BufferSnapshot,
) -> Range<usize> {
    let active_hunks = view.visible_hunks;
    let alignment_hunks = view.alignment_hunks;
    if !view.base_text_exists {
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
        if ranges_overlap(&hunk_point_range, &requested_range) {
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

    let original_snapshot = view.diffed_buffer;
    let mut edits_since_diff = Patch::new(
        buffer
            .edits_since::<Point>(&view.diffed_buffer.version)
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
    // Rows after the last hunk pair one to one through both texts' ends, so the buffer's end maps
    // to the base text's end even where their last lines differ in length, such as a last line
    // without a final newline whose whitespace a mode hides.
    let point_after_hunks = |point: Point, last_buffer_point: Point, last_base_point: Point| {
        if point == original_snapshot.max_point() {
            view.base_text.max_point()
        } else {
            last_base_point + (point - last_buffer_point)
        }
    };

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
                break point_after_hunks(original_start, last_buffer_range, last_base);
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
            point_after_hunks(original_end, last_buffer_range, last_base)
        }
    };

    let base_text = view.base_text;
    let end = base_text.point_to_offset(end_point.min(base_text.max_point()));
    if original_is_empty && zero_width_base_range.is_none() {
        return end..end;
    }
    let start = base_text.point_to_offset(start_point.min(base_text.max_point()));
    start.min(end)..end
}

/// Returns the last hunk whose start is less than or equal to the given position.
fn hunk_before_base_text_offset<'a>(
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

pub(crate) fn patch_for_buffer_range(
    view: ViewParts<'_>,
    range: RangeInclusive<Point>,
    buffer: &text::BufferSnapshot,
) -> Patch<Point> {
    if !view.base_text_exists {
        return Patch::new(vec![Edit {
            old: Point::zero()..buffer.max_point(),
            new: Point::zero()..Point::zero(),
        }]);
    }

    let mut edits_since_diff = Patch::new(
        buffer
            .edits_since::<Point>(&view.diffed_buffer.version)
            .collect::<Vec<_>>(),
    );
    edits_since_diff.invert();

    let mut start_point = edits_since_diff.old_to_new(*range.start());
    if let Some(first_edit) = edits_since_diff.edits().first() {
        start_point = start_point.min(first_edit.new.start);
    }

    let original_snapshot = view.diffed_buffer;
    let base_text = view.base_text;
    let hunks = view.alignment_hunks;
    let separate_touching = view.mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;

    let mut cursor = hunks.cursor(original_snapshot);
    hunk_before_buffer_anchor(
        original_snapshot.anchor_before(start_point),
        &mut cursor,
        original_snapshot,
    );
    if cursor.item().is_none() {
        cursor.next();
    }
    step_back_over_touching_hunks(&mut cursor, original_snapshot, base_text);

    let mut hunk_patch = Vec::new();
    let mut last_can_trim_end = false;
    if let Some(previous_hunk) = cursor.prev_item() {
        hunk_patch.push(Edit {
            old: Point::zero()..previous_hunk.buffer_range.end.to_point(original_snapshot),
            new: Point::zero()..previous_hunk.diff_base_byte_range.end.to_point(base_text),
        });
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

pub(crate) fn patch_for_base_text_range(
    view: ViewParts<'_>,
    range: RangeInclusive<Point>,
    buffer: &text::BufferSnapshot,
) -> Patch<Point> {
    if !view.base_text_exists {
        return Patch::new(vec![Edit {
            old: Point::zero()..Point::zero(),
            new: Point::zero()..buffer.max_point(),
        }]);
    }

    let edits_since_diff = buffer
        .edits_since::<Point>(&view.diffed_buffer.version)
        .collect::<Vec<_>>();

    let original_snapshot = view.diffed_buffer;
    let base_text = view.base_text;
    let separate_touching = view.mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines;
    let mut hunk_patch = Vec::new();
    let mut last_can_trim_end = false;
    let hunks = view.alignment_hunks;
    let mut cursor = hunks.cursor(original_snapshot);
    let hunk_before = hunk_before_base_text_offset(range.start().to_offset(base_text), &mut cursor);

    if let Some(first_edit) = edits_since_diff.first()
        && hunk_before.map_or_else(
            || {
                cursor.prev_item().is_some_and(|last_hunk| {
                    last_hunk.buffer_range.end.to_point(original_snapshot) >= first_edit.old.start
                })
            },
            |hunk| hunk.buffer_range.start.to_point(original_snapshot) >= first_edit.old.start,
        )
    {
        cursor.reset();
        hunk_before_buffer_anchor(
            original_snapshot.anchor_before(first_edit.old.start),
            &mut cursor,
            original_snapshot,
        );
    }
    if cursor.item().is_none() {
        cursor.next();
    }
    step_back_over_touching_hunks(&mut cursor, original_snapshot, base_text);
    if let Some(previous_hunk) = cursor.prev_item() {
        hunk_patch.push(Edit {
            old: Point::zero()..previous_hunk.diff_base_byte_range.end.to_point(base_text),
            new: Point::zero()..previous_hunk.buffer_range.end.to_point(original_snapshot),
        });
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

pub(crate) fn buffer_point_to_base_text_range(
    view: ViewParts<'_>,
    point: Point,
    buffer: &text::BufferSnapshot,
) -> Range<Point> {
    let patch = patch_for_buffer_range(view, point..=point, buffer);
    let edit = patch.edit_for_old_position(point);
    // `separate_touching_edits` may start a hunk that touches the hunk before it one character
    // late on both sides, so a point at that hunk's own start reads as the end of the hunk before.
    // Like any point at a hunk's start, it belongs to the hunk it starts.
    if view.mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines
        && edit.old.start < edit.old.end
        && point == edit.old.end
        && let Some(next) = patch.edits().iter().find(|next| next.old.start > point)
        && let Some(old_step) = next_line_char_len(buffer, point)
        && let Some(new_step) = next_line_char_len(view.base_text, edit.new.end)
        && next.old.start == Point::new(point.row, point.column + old_step)
        && next.new.start == Point::new(edit.new.end.row, edit.new.end.column + new_step)
    {
        return edit.new.end..next.new.end;
    }
    edit.new
}

pub(crate) fn buffer_point_to_base_text_point(
    view: ViewParts<'_>,
    point: Point,
    buffer: &text::BufferSnapshot,
) -> Point {
    let patch = patch_for_buffer_range(view, point..=point, buffer);
    let edit = patch.edit_for_old_position(point);
    let mapped = if point == edit.old.end {
        edit.new.end
    } else {
        edit.new.start
    };
    mapped_point_between_equivalent_rows(
        point,
        mapped,
        row_left_to_token_mapping(point, &edit.old),
        buffer,
        view.base_text,
    )
}

pub(crate) fn base_text_point_to_buffer_point(
    view: ViewParts<'_>,
    point: Point,
    buffer: &text::BufferSnapshot,
) -> Point {
    let patch = patch_for_base_text_range(view, point..=point, buffer);
    let edit = patch.edit_for_old_position(point);
    let mapped = if point == edit.old.end {
        edit.new.end
    } else {
        edit.new.start
    };
    mapped_point_between_equivalent_rows(
        point,
        mapped,
        row_left_to_token_mapping(point, &edit.old),
        view.base_text,
        buffer,
    )
}

fn next_line_char_len(snapshot: &text::BufferSnapshot, point: Point) -> Option<u32> {
    let character = snapshot.chars_at(point).next()?;
    if character == '\n' || character == '\r' {
        None
    } else {
        Some(character.len_utf8() as u32)
    }
}

/// Steps the cursor back over a run of alignment hunks that touch each other,
/// using the same test `push_disjoint_alignment_edit` merges on.
///
/// Each per-point patch builder collapses every hunk before the cursor into one edit that starts at
/// `Point::zero()`. A point at the start of a hunk seats the cursor one hunk earlier than a point
/// inside that hunk, so without this step the two points build patches of different shapes: for the
/// point inside, the prefix touches the hunk and merges with it, and everything in the merged edit
/// maps to the start of the other text. Stepping back to the run's first hunk gives both points the
/// run's own edit, which is how the naive builders already build it, and leaves the prefix clear of
/// the first edit.
fn step_back_over_touching_hunks(
    cursor: &mut sum_tree::Cursor<'_, '_, InternalDiffHunk, DiffHunkSummary>,
    original_snapshot: &text::BufferSnapshot,
    base_text: &text::BufferSnapshot,
) {
    while let Some(hunk) = cursor.item()
        && let Some(previous_hunk) = cursor.prev_item()
        && (previous_hunk.buffer_range.end.to_point(original_snapshot)
            >= hunk.buffer_range.start.to_point(original_snapshot)
            || previous_hunk.diff_base_byte_range.end.to_point(base_text)
                >= hunk.diff_base_byte_range.start.to_point(base_text))
    {
        cursor.prev();
    }
}

/// Keeps two touching edits apart, which only the mode that also ignores empty lines needs: it may
/// show two hunks that touch, kept apart so that acting on one never acts on the other, and a patch
/// whose edits touch would merge them, so a point in either would map through the merged edit
/// instead of its own. The later edit starts one character later on both sides, never past the end
/// of its row; failing that, the earlier edit, if it replaces rows on both sides, ends at the end
/// of its last row instead of the start of the next. Returns whether either worked.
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

/// Appends an alignment edit, merging it into the previous edit when the two
/// overlap or touch, because a `Patch` needs its edits disjoint and ordered.
/// `separate_touching` keeps touching edits apart instead where it can.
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

/// Whether the patch leaves this point's row to the token mapping.
///
/// A point no edit covers is one such point. So is the start of the row right after an edit:
/// `edit_for_old_position` hands back that edit for a point equal to its old end. That row may
/// still begin a touching edit, which the mode that also ignores empty lines allows, so this only
/// names a candidate row. A column on it moves when `column_between_equivalent_rows` finds the same
/// tokens on both sides, and stays where the patch put it otherwise. The patch's edits include the
/// alignment entries a mode hides, such as a removed blank line, and not only the hunks a view
/// shows, so both cases are decided here rather than by asking which hunks are visible.
fn row_left_to_token_mapping(point: Point, edit_old: &Range<Point>) -> bool {
    edit_old.is_empty() || (point == edit_old.end && point.column == 0)
}

/// The mapped point, moved onto the matching token when the two rows hold the
/// same content tokens, then clipped to the target snapshot.
///
/// Only a row the patch leaves to the token mapping is remapped, as `row_left_to_token_mapping`
/// decides. Elsewhere the rows on either side are not equivalent, the patch's own mapping is the
/// answer, and remapping would move columns that the whitespace modes never covered. The clip stays
/// for both cases: callers hand the result to `point_to_offset` and `anchor_before`, which reject a
/// point the target does not have.
fn mapped_point_between_equivalent_rows(
    from: Point,
    to: Point,
    token_mapped_row: bool,
    from_snapshot: &text::BufferSnapshot,
    to_snapshot: &text::BufferSnapshot,
) -> Point {
    let to = if !token_mapped_row {
        to
    } else {
        match (
            row_text(from_snapshot, from.row),
            row_text(to_snapshot, to.row),
        ) {
            (Some(from_row), Some(to_row)) => {
                column_between_equivalent_rows(&from_row, &to_row, from.column)
                    .map_or(to, |column| Point::new(to.row, column))
            }
            _ => to,
        }
    };
    to_snapshot.clip_point(to, Bias::Left)
}

fn row_text(snapshot: &text::BufferSnapshot, row: u32) -> Option<String> {
    if row > snapshot.max_point().row {
        return None;
    }
    let end = snapshot.line_len(row);
    Some(
        snapshot
            .text_for_range(Point::new(row, 0)..Point::new(row, end))
            .collect(),
    )
}

/// Maps a column from one row into another that holds the same content tokens in the same order,
/// which is what makes two rows equivalent under a whitespace filter. A column inside a token lands
/// at the same offset inside the matching token, and a column in the whitespace around tokens lands
/// as far into the matching gap as the other row's gap reaches. `None` when the two rows do not
/// hold the same tokens, so the caller keeps the mapping it already has.
///
/// Clipping an out-of-range column to the row's end is not enough on its own: it puts every column
/// past the first length difference at the end, so a token that is still on both rows maps past
/// itself and a selection of it comes back empty on the other side.
pub(crate) fn column_between_equivalent_rows(
    own_row: &str,
    other_row: &str,
    own_column: u32,
) -> Option<u32> {
    let own_tokens = ignore_whitespace_tokens(own_row, None);
    let other_tokens = ignore_whitespace_tokens(other_row, None);
    if own_tokens.len() != other_tokens.len()
        || own_tokens
            .iter()
            .zip(&other_tokens)
            .any(|((own, _), (other, _))| own != other)
    {
        return None;
    }

    let own_column = own_column as usize;
    for index in 0..own_tokens.len() {
        let own_range = own_tokens[index].1.clone();
        if own_column >= own_range.end {
            continue;
        }
        let other_range = other_tokens[index].1.clone();
        if own_column >= own_range.start {
            let offset = (own_column - own_range.start).min(other_range.len());
            return Some((other_range.start + offset) as u32);
        }
        let own_gap_start = if index == 0 {
            0
        } else {
            own_tokens[index - 1].1.end
        };
        let other_gap_start = if index == 0 {
            0
        } else {
            other_tokens[index - 1].1.end
        };
        let into = (own_column - own_gap_start).min(other_range.start - other_gap_start);
        return Some((other_gap_start + into) as u32);
    }

    let own_trailing = own_tokens.last().map_or(0, |token| token.1.end);
    let other_trailing = other_tokens.last().map_or(0, |token| token.1.end);
    let into = (own_column - own_trailing).min(other_row.len() - other_trailing);
    Some((other_trailing + into) as u32)
}

#[cfg(test)]
pub(crate) fn patch_for_buffer_range_naive(
    view: ViewParts<'_>,
    buffer: &text::BufferSnapshot,
) -> Patch<Point> {
    let original_snapshot = view.diffed_buffer;
    let base_text = view.base_text;

    let edits_since: Vec<Edit<Point>> = buffer
        .edits_since::<Point>(original_snapshot.version())
        .collect();
    let mut inverted_edits_since = Patch::new(edits_since);
    inverted_edits_since.invert();

    let entries = view.alignment_hunks.iter().map(|hunk| {
        (
            hunk.buffer_range.to_point(original_snapshot),
            base_text.offset_to_point(hunk.diff_base_byte_range.start)
                ..base_text.offset_to_point(hunk.diff_base_byte_range.end),
        )
    });
    let mut hunk_edits = reference_alignment_edits(
        entries,
        view.mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        original_snapshot,
        base_text,
    );
    if !view.base_text_exists && view.exact_hunks.is_empty() {
        hunk_edits.push(Edit {
            old: Point::zero()..original_snapshot.max_point(),
            new: Point::zero()..Point::zero(),
        });
    }
    inverted_edits_since.compose(hunk_edits)
}

#[cfg(test)]
pub(crate) fn patch_for_base_text_range_naive(
    view: ViewParts<'_>,
    buffer: &text::BufferSnapshot,
) -> Patch<Point> {
    let original_snapshot = view.diffed_buffer;
    let base_text = view.base_text;

    let entries = view.alignment_hunks.iter().map(|hunk| {
        (
            base_text.offset_to_point(hunk.diff_base_byte_range.start)
                ..base_text.offset_to_point(hunk.diff_base_byte_range.end),
            hunk.buffer_range.to_point(original_snapshot),
        )
    });
    let mut hunk_edits = reference_alignment_edits(
        entries,
        view.mode == WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines,
        base_text,
        original_snapshot,
    );
    if !view.base_text_exists && hunk_edits.is_empty() {
        hunk_edits.push(Edit {
            old: Point::zero()..Point::zero(),
            new: Point::zero()..original_snapshot.max_point(),
        });
    }
    let hunk_patch = Patch::new(hunk_edits);

    hunk_patch.compose(buffer.edits_since::<Point>(original_snapshot.version()))
}

/// The reference for the patch's hunk edits, written from the alignment rows and the two texts
/// alone so the random patch tests also check `push_disjoint_alignment_edit`. Entries that overlap
/// or touch on either side become one edit. Where touching edits stay apart, a touching entry first
/// tries to start one character later on both sides; failing that, an edit before it that replaces
/// rows on both sides tries to end at the end of its last row instead.
#[cfg(test)]
fn reference_alignment_edits(
    entries: impl Iterator<Item = (Range<Point>, Range<Point>)>,
    separate_touching: bool,
    old_text: &text::BufferSnapshot,
    new_text: &text::BufferSnapshot,
) -> Vec<Edit<Point>> {
    let after_first_character = |text: &text::BufferSnapshot, point: Point| {
        let character = text
            .chars_at(point)
            .next()
            .filter(|character| !matches!(character, '\n' | '\r'))?;
        Some(Point::new(
            point.row,
            point.column + character.len_utf8() as u32,
        ))
    };
    let end_of_last_row = |text: &text::BufferSnapshot, end: Point| {
        if end.column != 0 || end.row == 0 {
            return None;
        }
        let row = end.row - 1;
        let length = text.line_len(row);
        (length > 0).then(|| Point::new(row, length))
    };

    let mut edits: Vec<Edit<Point>> = Vec::new();
    let mut previous_replaces_both_sides = false;
    for (old, new) in entries {
        let replaces_both_sides = !old.is_empty() && !new.is_empty();
        let Some(previous) = edits
            .last_mut()
            .filter(|previous| previous.old.end >= old.start || previous.new.end >= new.start)
        else {
            edits.push(Edit { old, new });
            previous_replaces_both_sides = replaces_both_sides;
            continue;
        };
        if separate_touching {
            if replaces_both_sides
                && let Some(old_start) = after_first_character(old_text, old.start)
                && let Some(new_start) = after_first_character(new_text, new.start)
                && old_start <= old.end
                && new_start <= new.end
                && previous.old.end < old_start
                && previous.new.end < new_start
            {
                edits.push(Edit {
                    old: old_start..old.end,
                    new: new_start..new.end,
                });
                previous_replaces_both_sides = replaces_both_sides;
                continue;
            }
            if previous_replaces_both_sides
                && let Some(old_end) = end_of_last_row(old_text, previous.old.end)
                && let Some(new_end) = end_of_last_row(new_text, previous.new.end)
                && previous.old.start < old_end
                && previous.new.start < new_end
                && old_end < old.start
                && new_end < new.start
            {
                previous.old.end = old_end;
                previous.new.end = new_end;
                edits.push(Edit { old, new });
                previous_replaces_both_sides = replaces_both_sides;
                continue;
            }
        }
        previous.old.end = previous.old.end.max(old.end);
        previous.new.end = previous.new.end.max(new.end);
        previous_replaces_both_sides =
            previous.old.start < previous.old.end && previous.new.start < previous.new.end;
    }
    edits
}
