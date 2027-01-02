//! Movement module contains helper functions for calculating intended position
//! in editor given a given motion (e.g. it handles converting a "move left" command into coordinates in editor). It is exposed mostly for use by vim crate.

use super::{Bias, DisplayPoint, DisplaySnapshot, SelectionGoal, ToDisplayPoint};
use crate::{
    DisplayRow, EditorStyle, RowExt, ToOffset, ToPoint,
    scroll::{ScrollOffset, SharedScrollAnchor},
};
use gpui::{Pixels, WindowTextSystem};
use language::{CharClassifier, Point};
use multi_buffer::{MultiBufferOffset, MultiBufferRow, MultiBufferSnapshot};
use serde::Deserialize;
use workspace::searchable::Direction;

use std::{ops::Range, rc::Rc};

/// Defines search strategy for items in `movement` module.
/// `FindRange::SingeLine` only looks for a match on a single line at a time, whereas
/// `FindRange::MultiLine` keeps going until the end of a string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum FindRange {
    SingleLine,
    MultiLine,
}

/// TextLayoutDetails encompasses everything we need to move vertically
/// taking into account variable width characters.
pub struct TextLayoutDetails {
    pub(crate) text_system: Rc<WindowTextSystem>,
    pub(crate) editor_style: EditorStyle,
    pub(crate) rem_size: Pixels,
    pub scroll_anchor: SharedScrollAnchor,
    pub visible_rows: Option<f64>,
    pub vertical_scroll_margin: ScrollOffset,
}

/// Deleted diff rows are rendered for review but do not belong to the live
/// buffer, so the cursor should not be able to land in them.
pub(crate) fn is_deleted_diff_row(map: &DisplaySnapshot, row: DisplayRow) -> bool {
    map.row_infos(row)
        .next()
        .and_then(|info| info.diff_status)
        .is_some_and(|status| status.is_deleted())
}

fn live_row_above(map: &DisplaySnapshot, mut row: DisplayRow) -> Option<DisplayRow> {
    while is_deleted_diff_row(map, row) {
        if row.0 == 0 {
            return None;
        }
        row = DisplayRow(row.0 - 1);
    }
    Some(row)
}

fn live_row_below(map: &DisplaySnapshot, mut row: DisplayRow) -> Option<DisplayRow> {
    let max_row = map.max_point().row();
    while is_deleted_diff_row(map, row) {
        if row >= max_row {
            return None;
        }
        row = DisplayRow(row.0 + 1);
    }
    Some(row)
}

/// Returns the rows covered by the deleted diff block containing `row`, with
/// an exclusive end. Returns `None` when `row` is not deleted.
pub(crate) fn deleted_block_bounds(
    map: &DisplaySnapshot,
    row: DisplayRow,
) -> Option<Range<DisplayRow>> {
    if !is_deleted_diff_row(map, row) {
        return None;
    }

    let mut start = row;
    while start.0 > 0 && is_deleted_diff_row(map, DisplayRow(start.0 - 1)) {
        start = DisplayRow(start.0 - 1);
    }

    let max_row = map.max_point().row();
    let mut end = row;
    while end < max_row && is_deleted_diff_row(map, DisplayRow(end.0 + 1)) {
        end = DisplayRow(end.0 + 1);
    }

    Some(start..end.next_row())
}

/// Returns the deleted block containing `row`, or the block immediately above
/// or below it. Used to find the hunk a mouse click or cursor is next to.
pub(crate) fn deleted_block_near_row(
    map: &DisplaySnapshot,
    row: DisplayRow,
) -> Option<Range<DisplayRow>> {
    deleted_block_bounds(map, row)
        .or_else(|| {
            row.0
                .checked_add(1)
                .and_then(|row| deleted_block_bounds(map, DisplayRow(row)))
        })
        .or_else(|| {
            row.0
                .checked_sub(1)
                .and_then(|row| deleted_block_bounds(map, DisplayRow(row)))
        })
}

/// Returns the point on the nearest live row in the same excerpt, preserving
/// the column where possible. Returns `None` when `point` is not on a deleted
/// row or the block has no live neighbor in its excerpt.
pub(crate) fn nearest_live_point(
    map: &DisplaySnapshot,
    point: DisplayPoint,
) -> Option<DisplayPoint> {
    let block = deleted_block_bounds(map, point.row())?;

    let above = if block.start.0 > 0 {
        live_row_above(map, DisplayRow(block.start.0 - 1))
            .filter(|&row| in_same_excerpt(map, point.row(), row))
    } else {
        None
    };
    let below =
        live_row_below(map, block.end).filter(|&row| in_same_excerpt(map, point.row(), row));

    let target = match (above, below) {
        (Some(above), Some(below)) => {
            if point.row().0 - above.0 <= below.0 - point.row().0 {
                above
            } else {
                below
            }
        }
        (Some(above), None) => above,
        (None, Some(below)) => below,
        (None, None) => return None,
    };

    let column = point.column().min(map.line_len(target));
    Some(map.clip_point(DisplayPoint::new(target, column), Bias::Left))
}

/// Deleted rows belong to the excerpt that contains their hunk. Comparing
/// excerpts keeps movement from jumping into a neighboring excerpt in a
/// multi-file diff view.
fn in_same_excerpt(map: &DisplaySnapshot, origin_row: DisplayRow, target_row: DisplayRow) -> bool {
    let snapshot = map.buffer_snapshot();
    let origin_point = DisplayPoint::new(origin_row, 0).to_point(map);
    let target_point = DisplayPoint::new(target_row, 0).to_point(map);

    let Some((origin_buffer, origin_range)) =
        snapshot.excerpt_containing(origin_point..origin_point)
    else {
        return false;
    };
    let Some((target_buffer, target_range)) =
        snapshot.excerpt_containing(target_point..target_point)
    else {
        return false;
    };

    origin_buffer.remote_id() == target_buffer.remote_id() && origin_range == target_range
}

/// Returns a column to the left of the current point, wrapping
/// to the previous line if that point is at the start of line.
///
/// Deleted diff rows are skipped, matching the behavior of inline diffs in
/// other editors: movement lands at the end of the nearest live row above.
pub fn left(map: &DisplaySnapshot, point: DisplayPoint) -> DisplayPoint {
    let candidate = if point.column() > 0 {
        DisplayPoint::new(point.row(), point.column() - 1)
    } else if point.row().0 > 0 {
        let row = DisplayRow(point.row().0 - 1);
        DisplayPoint::new(row, map.line_len(row))
    } else {
        return map.clip_point(point, Bias::Left);
    };

    let clipped = map.clip_point(candidate, Bias::Left);
    if !map.buffer_snapshot().has_diff_hunks() {
        return clipped;
    }

    let deleted_row = if is_deleted_diff_row(map, candidate.row()) {
        Some(candidate.row())
    } else if is_deleted_diff_row(map, clipped.row()) {
        Some(clipped.row())
    } else {
        None
    };
    let Some(mut row) = deleted_row else {
        return clipped;
    };

    while row.0 > 0 && is_deleted_diff_row(map, row) {
        row = DisplayRow(row.0 - 1);
    }

    if is_deleted_diff_row(map, row) || !in_same_excerpt(map, point.row(), row) {
        return map.clip_point(point, Bias::Left);
    }

    let target = map.clip_point(DisplayPoint::new(row, map.line_len(row)), Bias::Left);
    if target.row() != row {
        return map.clip_point(point, Bias::Left);
    }
    target
}

/// Returns a column to the left of the current point, doing nothing if
/// that point is already at the start of line.
pub fn saturating_left(map: &DisplaySnapshot, mut point: DisplayPoint) -> DisplayPoint {
    if point.column() > 0 {
        *point.column_mut() -= 1;
    } else if point.column() == 0 {
        // If the current sofr_wrap mode is used, the column corresponding to the display is 0,
        //  which does not necessarily mean that the actual beginning of a paragraph
        if map.display_point_to_fold_point(point, Bias::Left).column() > 0 {
            return left(map, point);
        }
    }
    map.clip_point(point, Bias::Left)
}

/// Returns a column to the right of the current point, wrapping
/// to the next line if that point is at the end of line.
///
/// Deleted diff rows are skipped, matching the behavior of inline diffs in
/// other editors: movement lands at the start of the nearest live row below.
pub fn right(map: &DisplaySnapshot, point: DisplayPoint) -> DisplayPoint {
    let candidate = if point.column() < map.line_len(point.row()) {
        DisplayPoint::new(point.row(), point.column() + 1)
    } else if point.row() < map.max_point().row() {
        DisplayPoint::new(DisplayRow(point.row().0 + 1), 0)
    } else {
        return map.clip_point(point, Bias::Right);
    };

    let clipped = map.clip_point(candidate, Bias::Right);
    if !map.buffer_snapshot().has_diff_hunks() {
        return clipped;
    }

    let deleted_row = if is_deleted_diff_row(map, candidate.row()) {
        Some(candidate.row())
    } else if is_deleted_diff_row(map, clipped.row()) {
        Some(clipped.row())
    } else {
        None
    };
    let Some(mut row) = deleted_row else {
        return clipped;
    };

    let max_row = map.max_point().row();
    while row < max_row && is_deleted_diff_row(map, row) {
        row = DisplayRow(row.0 + 1);
    }

    if is_deleted_diff_row(map, row) || !in_same_excerpt(map, point.row(), row) {
        return map.clip_point(point, Bias::Right);
    }

    let target = map.clip_point(DisplayPoint::new(row, 0), Bias::Right);
    if target.row() != row {
        return map.clip_point(point, Bias::Right);
    }
    target
}

/// Returns a column to the right of the current point, not performing any wrapping
/// if that point is already at the end of line.
pub fn saturating_right(map: &DisplaySnapshot, mut point: DisplayPoint) -> DisplayPoint {
    *point.column_mut() += 1;
    map.clip_point(point, Bias::Right)
}

/// Returns a display point for the preceding displayed line (which might be a soft-wrapped line).
pub fn up(
    map: &DisplaySnapshot,
    start: DisplayPoint,
    goal: SelectionGoal,
    preserve_column_at_start: bool,
    text_layout_details: &TextLayoutDetails,
) -> (DisplayPoint, SelectionGoal) {
    up_by_rows(
        map,
        start,
        1,
        goal,
        preserve_column_at_start,
        text_layout_details,
    )
}

/// Returns a display point for the next displayed line (which might be a soft-wrapped line).
pub fn down(
    map: &DisplaySnapshot,
    start: DisplayPoint,
    goal: SelectionGoal,
    preserve_column_at_end: bool,
    text_layout_details: &TextLayoutDetails,
) -> (DisplayPoint, SelectionGoal) {
    down_by_rows(
        map,
        start,
        1,
        goal,
        preserve_column_at_end,
        text_layout_details,
    )
}

pub(crate) fn up_by_rows(
    map: &DisplaySnapshot,
    start: DisplayPoint,
    row_count: u32,
    goal: SelectionGoal,
    preserve_column_at_start: bool,
    text_layout_details: &TextLayoutDetails,
) -> (DisplayPoint, SelectionGoal) {
    let goal_x = match goal {
        SelectionGoal::HorizontalPosition(x) => x.into(),
        SelectionGoal::WrappedHorizontalPosition((_, x)) => x.into(),
        SelectionGoal::HorizontalRange { end, .. } => end.into(),
        _ => map.x_for_display_point(start, text_layout_details),
    };

    let prev_row = DisplayRow(start.row().0.saturating_sub(row_count));
    let prev_row = if map.buffer_snapshot().has_diff_hunks() && is_deleted_diff_row(map, prev_row) {
        // Deleted diff rows are review-only, so vertical movement skips the
        // whole block instead of stopping inside it.
        let Some(live_row) = live_row_above(map, prev_row) else {
            return (start, goal);
        };
        live_row
    } else {
        prev_row
    };
    let mut point = map.clip_point(
        DisplayPoint::new(prev_row, map.line_len(prev_row)),
        Bias::Left,
    );
    if point.row() < start.row() {
        *point.column_mut() = map.display_column_for_x(point.row(), goal_x, text_layout_details)
    } else if preserve_column_at_start {
        return (start, goal);
    } else {
        point = DisplayPoint::new(DisplayRow(0), 0);
    }

    let mut clipped_point = map.clip_point(point, Bias::Left);
    if clipped_point.row() < point.row() {
        clipped_point = map.clip_point(point, Bias::Right);
    }
    (
        clipped_point,
        SelectionGoal::HorizontalPosition(goal_x.into()),
    )
}

pub(crate) fn down_by_rows(
    map: &DisplaySnapshot,
    start: DisplayPoint,
    row_count: u32,
    goal: SelectionGoal,
    preserve_column_at_end: bool,
    text_layout_details: &TextLayoutDetails,
) -> (DisplayPoint, SelectionGoal) {
    let goal_x = match goal {
        SelectionGoal::HorizontalPosition(x) => x.into(),
        SelectionGoal::WrappedHorizontalPosition((_, x)) => x.into(),
        SelectionGoal::HorizontalRange { end, .. } => end.into(),
        _ => map.x_for_display_point(start, text_layout_details),
    };

    let new_row = DisplayRow(start.row().0 + row_count);
    let new_row = if map.buffer_snapshot().has_diff_hunks() && is_deleted_diff_row(map, new_row) {
        // Deleted diff rows are review-only, so vertical movement skips the
        // whole block instead of stopping inside it.
        let Some(live_row) = live_row_below(map, new_row) else {
            return (start, goal);
        };
        live_row
    } else {
        new_row
    };
    let mut point = map.clip_point(DisplayPoint::new(new_row, 0), Bias::Right);
    if point.row() > start.row() {
        *point.column_mut() = map.display_column_for_x(point.row(), goal_x, text_layout_details)
    } else if preserve_column_at_end {
        return (start, goal);
    } else {
        point = map.max_point();
    }

    let mut clipped_point = map.clip_point(point, Bias::Right);
    if clipped_point.row() > point.row() {
        clipped_point = map.clip_point(point, Bias::Left);
    }
    (
        clipped_point,
        SelectionGoal::HorizontalPosition(goal_x.into()),
    )
}

/// Returns a position of the start of line.
///
/// It's always going to be the start of a logical line.
/// If you want to stop at last indented position or soft boundaries,
/// use [`indented_line_beginning`] instead.
pub fn line_beginning(map: &DisplaySnapshot, display_point: DisplayPoint) -> DisplayPoint {
    map.prev_line_boundary(display_point.to_point(map)).1
}

/// Returns the last indented position or the start of a given line.
///
/// If `stop_at_soft_boundaries` is true, the returned [`DisplayPoint`] is that of a
/// displayed line (e.g. if there's soft wrap it's gonna be returned),
/// otherwise it's always going to be a start of a logical line.
pub fn indented_line_beginning(
    map: &DisplaySnapshot,
    display_point: DisplayPoint,
    stop_at_soft_boundaries: bool,
    stop_at_indent: bool,
) -> DisplayPoint {
    let point = display_point.to_point(map);
    let soft_line_start = map.clip_point(DisplayPoint::new(display_point.row(), 0), Bias::Right);
    let indent_start = Point::new(
        point.row,
        map.buffer_snapshot()
            .indent_size_for_line(MultiBufferRow(point.row))
            .len,
    )
    .to_display_point(map);
    let line_start = map.prev_line_boundary(point).1;

    if stop_at_soft_boundaries && soft_line_start > indent_start && display_point != soft_line_start
    {
        soft_line_start
    } else if stop_at_indent && (display_point > indent_start || display_point == line_start) {
        indent_start
    } else {
        line_start
    }
}

/// Returns a position of the end of line.
///
/// If `stop_at_soft_boundaries` is true, the returned position is that of the
/// displayed line (e.g. it could actually be in the middle of a text line if that line is soft-wrapped).
/// Otherwise it's always going to be the end of a logical line.
pub fn line_end(
    map: &DisplaySnapshot,
    display_point: DisplayPoint,
    stop_at_soft_boundaries: bool,
) -> DisplayPoint {
    let soft_line_end = map.clip_point(
        DisplayPoint::new(display_point.row(), map.line_len(display_point.row())),
        Bias::Left,
    );
    if stop_at_soft_boundaries && display_point != soft_line_end {
        soft_line_end
    } else {
        map.next_line_boundary(display_point.to_point(map)).1
    }
}

/// Returns a position of the previous word boundary, where a word character is defined as either
/// uppercase letter, lowercase letter, '_' character or language-specific word character (like '-' in CSS).
pub fn previous_word_start(
    map: &DisplaySnapshot,
    point: DisplayPoint,
    skip_punctuation: bool,
) -> DisplayPoint {
    let raw_point = point.to_point(map);
    let classifier = map.buffer_snapshot().char_classifier_at(raw_point);

    let mut is_first_iteration = true;
    find_preceding_boundary_display_point(map, point, FindRange::MultiLine, &mut |left, right| {
        if skip_punctuation
            && is_first_iteration
            && classifier.is_punctuation(right)
            && !classifier.is_punctuation(left)
            && left != '\n'
        {
            is_first_iteration = false;
            return false;
        }
        is_first_iteration = false;

        (classifier.kind(left) != classifier.kind(right) && !classifier.is_whitespace(right))
            || left == '\n'
    })
}

/// Returns a position of the previous word boundary, where a word character is defined as either
/// uppercase letter, lowercase letter, '_' character, language-specific word character (like '-' in CSS) or newline.
pub fn previous_word_start_or_newline(map: &DisplaySnapshot, point: DisplayPoint) -> DisplayPoint {
    let raw_point = point.to_point(map);
    let classifier = map.buffer_snapshot().char_classifier_at(raw_point);

    find_preceding_boundary_display_point(map, point, FindRange::MultiLine, &mut |left, right| {
        (classifier.kind(left) != classifier.kind(right) && !classifier.is_whitespace(right))
            || left == '\n'
            || right == '\n'
    })
}

/// Text movements are too greedy, making deletions too greedy too.
/// Makes deletions more ergonomic by potentially reducing the deletion range based on its text contents:
/// * whitespace sequences with length >= 2 stop the deletion after removal (despite movement jumping over the word behind the whitespaces)
/// * brackets stop the deletion after removal (despite movement currently not accounting for these and jumping over)
pub fn adjust_greedy_deletion(
    map: &DisplaySnapshot,
    delete_from: DisplayPoint,
    delete_until: DisplayPoint,
    ignore_brackets: bool,
) -> DisplayPoint {
    if delete_from == delete_until {
        return delete_until;
    }
    let is_backward = delete_from > delete_until;
    let delete_range = if is_backward {
        map.display_point_to_point(delete_until, Bias::Left)
            .to_offset(map.buffer_snapshot())
            ..map
                .display_point_to_point(delete_from, Bias::Right)
                .to_offset(map.buffer_snapshot())
    } else {
        map.display_point_to_point(delete_from, Bias::Left)
            .to_offset(map.buffer_snapshot())
            ..map
                .display_point_to_point(delete_until, Bias::Right)
                .to_offset(map.buffer_snapshot())
    };

    let trimmed_delete_range = if ignore_brackets {
        delete_range
    } else {
        let brackets_in_delete_range = map
            .buffer_snapshot()
            .bracket_ranges(delete_range.clone())
            .into_iter()
            .flatten()
            .flat_map(|(left_bracket, right_bracket)| {
                [
                    left_bracket.start,
                    left_bracket.end,
                    right_bracket.start,
                    right_bracket.end,
                ]
            })
            .filter(|&bracket| delete_range.start < bracket && bracket < delete_range.end);
        let closest_bracket = if is_backward {
            brackets_in_delete_range.max()
        } else {
            brackets_in_delete_range.min()
        };

        if is_backward {
            closest_bracket.unwrap_or(delete_range.start)..delete_range.end
        } else {
            delete_range.start..closest_bracket.unwrap_or(delete_range.end)
        }
    };

    let mut whitespace_sequences = Vec::new();
    let mut current_offset = trimmed_delete_range.start;
    let mut whitespace_sequence_length = MultiBufferOffset(0);
    let mut whitespace_sequence_start = MultiBufferOffset(0);
    for ch in map
        .buffer_snapshot()
        .text_for_range(trimmed_delete_range.clone())
        .flat_map(str::chars)
    {
        if ch.is_whitespace() {
            if whitespace_sequence_length == MultiBufferOffset(0) {
                whitespace_sequence_start = current_offset;
            }
            whitespace_sequence_length += 1;
        } else {
            if whitespace_sequence_length >= MultiBufferOffset(2) {
                whitespace_sequences.push((whitespace_sequence_start, current_offset));
            }
            whitespace_sequence_start = MultiBufferOffset(0);
            whitespace_sequence_length = MultiBufferOffset(0);
        }
        current_offset += ch.len_utf8();
    }
    if whitespace_sequence_length >= MultiBufferOffset(2) {
        whitespace_sequences.push((whitespace_sequence_start, current_offset));
    }

    let closest_whitespace_end = if is_backward {
        whitespace_sequences.last().map(|&(start, _)| start)
    } else {
        whitespace_sequences.first().map(|&(_, end)| end)
    };

    closest_whitespace_end
        .unwrap_or_else(|| {
            if is_backward {
                trimmed_delete_range.start
            } else {
                trimmed_delete_range.end
            }
        })
        .to_display_point(map)
}

/// Returns a position of the previous subword boundary, where a subword is defined as a run of
/// word characters of the same "subkind" - where subcharacter kinds are '_' character,
/// lowerspace characters and uppercase characters.
pub fn previous_subword_start(map: &DisplaySnapshot, point: DisplayPoint) -> DisplayPoint {
    let raw_point = point.to_point(map);
    let classifier = map.buffer_snapshot().char_classifier_at(raw_point);

    find_preceding_boundary_display_point(map, point, FindRange::MultiLine, &mut |left, right| {
        is_subword_start(left, right, &classifier) || left == '\n' || right == '\n'
    })
}

/// Returns a position of the previous subword boundary, where a subword is defined as a run of
/// word characters of the same "subkind" - where subcharacter kinds are '_' character,
/// lowerspace characters and uppercase characters or newline.
pub fn previous_subword_start_or_newline(
    map: &DisplaySnapshot,
    point: DisplayPoint,
) -> DisplayPoint {
    let raw_point = point.to_point(map);
    let classifier = map.buffer_snapshot().char_classifier_at(raw_point);

    find_preceding_boundary_display_point(map, point, FindRange::MultiLine, &mut |left, right| {
        (is_subword_start(left, right, &classifier)) || left == '\n' || right == '\n'
    })
}

pub fn is_subword_start(left: char, right: char, classifier: &CharClassifier) -> bool {
    let is_word_start = classifier.kind(left) != classifier.kind(right) && !right.is_whitespace();
    let is_subword_start = classifier.is_word('-') && left == '-' && right != '-'
        || left == '_' && right != '_'
        || left != '_' && right == '_'
        || left.is_lowercase() && right.is_uppercase();
    is_word_start || is_subword_start
}

/// Returns a position of the next word boundary, where a word character is defined as either
/// uppercase letter, lowercase letter, '_' character or language-specific word character (like '-' in CSS).
pub fn next_word_end(
    map: &DisplaySnapshot,
    point: DisplayPoint,
    skip_punctuation: bool,
) -> DisplayPoint {
    let raw_point = point.to_point(map);
    let classifier = map.buffer_snapshot().char_classifier_at(raw_point);
    let mut is_first_iteration = true;
    find_boundary(map, point, FindRange::MultiLine, &mut |left, right| {
        if skip_punctuation
            && is_first_iteration
            && classifier.is_punctuation(left)
            && !classifier.is_punctuation(right)
            && right != '\n'
        {
            is_first_iteration = false;
            return false;
        }
        is_first_iteration = false;

        (classifier.kind(left) != classifier.kind(right) && !classifier.is_whitespace(left))
            || right == '\n'
    })
}

/// Returns a position of the next word boundary, where a word character is defined as either
/// uppercase letter, lowercase letter, '_' character, language-specific word character (like '-' in CSS) or newline.
pub fn next_word_end_or_newline(map: &DisplaySnapshot, point: DisplayPoint) -> DisplayPoint {
    let raw_point = point.to_point(map);
    let classifier = map.buffer_snapshot().char_classifier_at(raw_point);

    let mut on_starting_row = true;
    find_boundary(map, point, FindRange::MultiLine, &mut |left, right| {
        if left == '\n' {
            on_starting_row = false;
        }
        (classifier.kind(left) != classifier.kind(right)
            && ((on_starting_row && !left.is_whitespace())
                || (!on_starting_row && !right.is_whitespace())))
            || right == '\n'
    })
}

/// Returns a position of the next subword boundary, where a subword is defined as a run of
/// word characters of the same "subkind" - where subcharacter kinds are '_' character,
/// lowerspace characters and uppercase characters.
pub fn next_subword_end(map: &DisplaySnapshot, point: DisplayPoint) -> DisplayPoint {
    let raw_point = point.to_point(map);
    let classifier = map.buffer_snapshot().char_classifier_at(raw_point);

    find_boundary(map, point, FindRange::MultiLine, &mut |left, right| {
        is_subword_end(left, right, &classifier) || left == '\n' || right == '\n'
    })
}

/// Returns a position of the next subword boundary, where a subword is defined as a run of
/// word characters of the same "subkind" - where subcharacter kinds are '_' character,
/// lowerspace characters and uppercase characters or newline.
pub fn next_subword_end_or_newline(map: &DisplaySnapshot, point: DisplayPoint) -> DisplayPoint {
    let raw_point = point.to_point(map);
    let classifier = map.buffer_snapshot().char_classifier_at(raw_point);

    let mut on_starting_row = true;
    find_boundary(map, point, FindRange::MultiLine, &mut |left, right| {
        if left == '\n' {
            on_starting_row = false;
        }
        ((classifier.kind(left) != classifier.kind(right)
            || is_subword_boundary_end(left, right, &classifier))
            && ((on_starting_row && !left.is_whitespace())
                || (!on_starting_row && !right.is_whitespace())))
            || right == '\n'
    })
}

pub fn is_subword_end(left: char, right: char, classifier: &CharClassifier) -> bool {
    let is_word_end =
        (classifier.kind(left) != classifier.kind(right)) && !classifier.is_whitespace(left);
    is_word_end || is_subword_boundary_end(left, right, classifier)
}

/// Returns true if the transition from `left` to `right` is a subword boundary,
/// such as case changes, underscores, or dashes. Does not include word boundaries like whitespace.
fn is_subword_boundary_end(left: char, right: char, classifier: &CharClassifier) -> bool {
    classifier.is_word('-') && left != '-' && right == '-'
        || left != '_' && right == '_'
        || left == '_' && right != '_'
        || left.is_lowercase() && right.is_uppercase()
}

/// Returns a position of the start of the current paragraph, where a paragraph
/// is defined as a run of non-blank lines.
pub fn start_of_paragraph(
    map: &DisplaySnapshot,
    display_point: DisplayPoint,
    mut count: usize,
) -> DisplayPoint {
    let point = display_point.to_point(map);
    if point.row == 0 {
        return DisplayPoint::zero();
    }

    let mut found_non_blank_line = false;
    for row in (0..point.row + 1).rev() {
        let blank = map.buffer_snapshot().is_line_blank(MultiBufferRow(row));
        if found_non_blank_line && blank {
            if count <= 1 {
                return Point::new(row, 0).to_display_point(map);
            }
            count -= 1;
            found_non_blank_line = false;
        }

        found_non_blank_line |= !blank;
    }

    DisplayPoint::zero()
}

/// Returns a position of the end of the current paragraph, where a paragraph
/// is defined as a run of non-blank lines.
pub fn end_of_paragraph(
    map: &DisplaySnapshot,
    display_point: DisplayPoint,
    mut count: usize,
) -> DisplayPoint {
    let point = display_point.to_point(map);
    if point.row == map.buffer_snapshot().max_row().0 {
        return map.max_point();
    }

    let mut found_non_blank_line = false;
    for row in point.row..=map.buffer_snapshot().max_row().0 {
        let blank = map.buffer_snapshot().is_line_blank(MultiBufferRow(row));
        if found_non_blank_line && blank {
            if count <= 1 {
                return Point::new(row, 0).to_display_point(map);
            }
            count -= 1;
            found_non_blank_line = false;
        }

        found_non_blank_line |= !blank;
    }

    map.max_point()
}

/// Returns whether `row` is part of a comment paragraph: a line whose first
/// non-whitespace character lies within a comment scope and which contains at
/// least one alphanumeric character.
///
/// This intentionally excludes:
/// - blank lines and code lines,
/// - end-of-line comments preceded by code (the first non-whitespace character
///   is then code, not a comment),
/// - "blank"/divider comment lines such as a bare `//` or `// -----` (no
///   alphanumeric content), which act as paragraph separators.
fn is_comment_paragraph_line(snapshot: &MultiBufferSnapshot, row: u32) -> bool {
    let buffer_row = MultiBufferRow(row);
    if snapshot.is_line_blank(buffer_row) {
        return false;
    }
    let indent_len = snapshot.indent_size_for_line(buffer_row).len;
    let indent_end = Point::new(row, indent_len);
    let in_comment = snapshot.language_scope_at(indent_end).is_some_and(|scope| {
        matches!(
            scope.override_name(),
            Some("comment") | Some("comment.inclusive")
        )
    });
    if !in_comment {
        return false;
    }
    let line_end = Point::new(row, snapshot.line_len(buffer_row));
    snapshot
        .text_for_range(indent_end..line_end)
        .flat_map(|chunk| chunk.chars())
        .any(|c| c.is_alphanumeric())
}

/// Returns the position of the first non-whitespace character of the next or
/// previous comment paragraph, relative to `from`.
///
/// A comment paragraph is a run of consecutive comment lines (see
/// [`is_comment_paragraph_line`]); paragraphs are separated by blank lines, code
/// lines, and blank/divider comment lines. If no such paragraph exists in the
/// requested direction, `from` is returned unchanged.
///
/// Both directions always move to a *different* paragraph than the one the
/// caret is in: when the caret is inside a comment paragraph, the entire
/// current paragraph is skipped, so `Prev` lands on the previous paragraph's
/// start rather than the current paragraph's own start.
pub fn comment_paragraph(
    map: &DisplaySnapshot,
    from: DisplayPoint,
    direction: Direction,
) -> DisplayPoint {
    let snapshot = map.buffer_snapshot();
    let from_point = from.to_point(map);
    let max_row = snapshot.max_row().0;

    let is_paragraph_start = |row: u32| {
        is_comment_paragraph_line(snapshot, row)
            && (row == 0 || !is_comment_paragraph_line(snapshot, row - 1))
    };
    let paragraph_start_point =
        |row: u32| Point::new(row, snapshot.indent_size_for_line(MultiBufferRow(row)).len);

    let target = match direction {
        Direction::Next => (from_point.row..=max_row).find_map(|row| {
            let point = paragraph_start_point(row);
            (point > from_point && is_paragraph_start(row)).then_some(point)
        }),
        Direction::Prev => {
            // If the caret is within a comment paragraph, skip over the whole
            // current paragraph so we land on the *previous* paragraph rather
            // than stopping at the current paragraph's own start.
            let mut boundary_row = from_point.row;
            if is_comment_paragraph_line(snapshot, boundary_row) {
                while boundary_row > 0 && is_comment_paragraph_line(snapshot, boundary_row - 1) {
                    boundary_row -= 1;
                }
                (0..boundary_row)
                    .rev()
                    .find_map(|row| is_paragraph_start(row).then(|| paragraph_start_point(row)))
            } else {
                (0..=from_point.row).rev().find_map(|row| {
                    let point = paragraph_start_point(row);
                    (point < from_point && is_paragraph_start(row)).then_some(point)
                })
            }
        }
    };

    match target {
        Some(point) => map.clip_point(point.to_display_point(map), Bias::Right),
        None => from,
    }
}

pub fn start_of_excerpt(
    map: &DisplaySnapshot,
    display_point: DisplayPoint,
    direction: Direction,
) -> DisplayPoint {
    let point = map.display_point_to_point(display_point, Bias::Left);
    let Some((_, excerpt_range)) = map.buffer_snapshot().excerpt_containing(point..point) else {
        return display_point;
    };
    match direction {
        Direction::Prev => {
            let Some(start_anchor) = map.anchor_in_excerpt(excerpt_range.context.start) else {
                return display_point;
            };
            let mut start = start_anchor.to_display_point(map);
            if start >= display_point && start.row() > DisplayRow(0) {
                let Some(excerpt) = map.buffer_snapshot().excerpt_before(start_anchor) else {
                    return display_point;
                };
                if let Some(start_anchor) = map.anchor_in_excerpt(excerpt.context.start) {
                    start = start_anchor.to_display_point(map);
                }
            }
            start
        }
        Direction::Next => {
            let Some(end_anchor) = map.anchor_in_excerpt(excerpt_range.context.end) else {
                return display_point;
            };
            let mut end = end_anchor.to_display_point(map);
            *end.row_mut() += 1;
            map.clip_point(end, Bias::Right)
        }
    }
}

pub fn end_of_excerpt(
    map: &DisplaySnapshot,
    display_point: DisplayPoint,
    direction: Direction,
) -> DisplayPoint {
    let point = map.display_point_to_point(display_point, Bias::Left);
    let Some((_, excerpt_range)) = map.buffer_snapshot().excerpt_containing(point..point) else {
        return display_point;
    };
    match direction {
        Direction::Prev => {
            let Some(start_anchor) = map.anchor_in_excerpt(excerpt_range.context.start) else {
                return display_point;
            };
            let mut start = start_anchor.to_display_point(map);
            if start.row() > DisplayRow(0) {
                *start.row_mut() -= 1;
            }
            start = map.clip_point(start, Bias::Left);
            *start.column_mut() = 0;
            start
        }
        Direction::Next => {
            let Some(end_anchor) = map.anchor_in_excerpt(excerpt_range.context.end) else {
                return display_point;
            };
            let mut end = end_anchor.to_display_point(map);
            *end.column_mut() = 0;
            if end <= display_point {
                *end.row_mut() += 1;
                let point_end = map.display_point_to_point(end, Bias::Right);
                let Some((_, excerpt_range)) = map
                    .buffer_snapshot()
                    .excerpt_containing(point_end..point_end)
                else {
                    return display_point;
                };
                if let Some(end_anchor) = map.anchor_in_excerpt(excerpt_range.context.end) {
                    end = end_anchor.to_display_point(map);
                }
                *end.column_mut() = 0;
            }
            end
        }
    }
}

/// Scans for a boundary preceding the given start point `from` until a boundary is found,
/// indicated by the given predicate returning true.
/// The predicate is called with the character to the left and right of the candidate boundary location.
/// If FindRange::SingleLine is specified and no boundary is found before the start of the current line, the start of the current line will be returned.
pub fn find_preceding_boundary_point(
    buffer_snapshot: &MultiBufferSnapshot,
    from: Point,
    find_range: FindRange,
    is_boundary: &mut dyn FnMut(char, char) -> bool,
) -> Point {
    let mut prev_ch = None;
    let mut offset = from.to_offset(buffer_snapshot);

    for ch in buffer_snapshot.reversed_chars_at(offset) {
        if find_range == FindRange::SingleLine && ch == '\n' {
            break;
        }
        if let Some(prev_ch) = prev_ch
            && is_boundary(ch, prev_ch)
        {
            break;
        }

        offset -= ch.len_utf8();
        prev_ch = Some(ch);
    }

    offset.to_point(buffer_snapshot)
}

/// Scans for a boundary preceding the given start point `from` until a boundary is found,
/// indicated by the given predicate returning true.
/// The predicate is called with the character to the left and right of the candidate boundary location.
/// If FindRange::SingleLine is specified and no boundary is found before the start of the current line, the start of the current line will be returned.
pub fn find_preceding_boundary_display_point(
    map: &DisplaySnapshot,
    from: DisplayPoint,
    find_range: FindRange,
    is_boundary: &mut dyn FnMut(char, char) -> bool,
) -> DisplayPoint {
    let result = find_preceding_boundary_point(
        map.buffer_snapshot(),
        from.to_point(map),
        find_range,
        is_boundary,
    );
    map.clip_point(result.to_display_point(map), Bias::Left)
}

/// Scans for a boundary following the given start point until a boundary is found, indicated by the
/// given predicate returning true. The predicate is called with the character to the left and right
/// of the candidate boundary location, and will be called with `\n` characters indicating the start
/// or end of a line. The function supports optionally returning the point just before the boundary
/// is found via return_point_before_boundary.
pub fn find_boundary_point(
    map: &DisplaySnapshot,
    from: DisplayPoint,
    find_range: FindRange,
    is_boundary: &mut dyn FnMut(char, char) -> bool,
    return_point_before_boundary: bool,
) -> DisplayPoint {
    let mut offset = from.to_offset(map, Bias::Right);
    let mut prev_offset = offset;
    let mut prev_ch = None;

    for ch in map.buffer_snapshot().chars_at(offset) {
        if find_range == FindRange::SingleLine && ch == '\n' {
            break;
        }
        if let Some(prev_ch) = prev_ch
            && is_boundary(prev_ch, ch)
        {
            if return_point_before_boundary {
                let point = prev_offset.to_point(map.buffer_snapshot());
                return map.clip_point(map.point_to_display_point(point, Bias::Right), Bias::Right);
            } else {
                break;
            }
        }
        prev_offset = offset;
        offset += ch.len_utf8();
        prev_ch = Some(ch);
    }
    let point = offset.to_point(map.buffer_snapshot());
    map.clip_point(map.point_to_display_point(point, Bias::Right), Bias::Right)
}

pub fn find_preceding_boundary_trail(
    map: &DisplaySnapshot,
    head: DisplayPoint,
    is_boundary: &mut dyn FnMut(char, char) -> bool,
) -> (Option<DisplayPoint>, DisplayPoint) {
    let mut offset = head.to_offset(map, Bias::Left);
    let mut trail_offset = None;

    let mut prev_ch = map.buffer_snapshot().chars_at(offset).next();
    let mut forward = map.buffer_snapshot().reversed_chars_at(offset).peekable();

    // Skip newlines
    while let Some(&ch) = forward.peek() {
        if ch == '\n' {
            prev_ch = forward.next();
            offset -= ch.len_utf8();
            trail_offset = Some(offset);
        } else {
            break;
        }
    }

    // Find the boundary
    let start_offset = offset;
    for ch in forward {
        if let Some(prev_ch) = prev_ch
            && is_boundary(prev_ch, ch)
        {
            if start_offset == offset {
                trail_offset = Some(offset);
            } else {
                break;
            }
        }
        offset -= ch.len_utf8();
        prev_ch = Some(ch);
    }

    let trail = trail_offset
        .map(|trail_offset| map.clip_point(trail_offset.to_display_point(map), Bias::Left));

    (
        trail,
        map.clip_point(offset.to_display_point(map), Bias::Left),
    )
}

/// Finds the location of a boundary
pub fn find_boundary_trail(
    map: &DisplaySnapshot,
    head: DisplayPoint,
    is_boundary: &mut dyn FnMut(char, char) -> bool,
) -> (Option<DisplayPoint>, DisplayPoint) {
    let mut offset = head.to_offset(map, Bias::Right);
    let mut trail_offset = None;

    let mut prev_ch = map.buffer_snapshot().reversed_chars_at(offset).next();
    let mut forward = map.buffer_snapshot().chars_at(offset).peekable();

    // Skip newlines
    while let Some(&ch) = forward.peek() {
        if ch == '\n' {
            prev_ch = forward.next();
            offset += ch.len_utf8();
            trail_offset = Some(offset);
        } else {
            break;
        }
    }

    // Find the boundary
    let start_offset = offset;
    for ch in forward {
        if let Some(prev_ch) = prev_ch
            && is_boundary(prev_ch, ch)
        {
            if start_offset == offset {
                trail_offset = Some(offset);
            } else {
                break;
            }
        }
        offset += ch.len_utf8();
        prev_ch = Some(ch);
    }

    let trail = trail_offset.map(|trail_offset| {
        let point = trail_offset.to_point(map.buffer_snapshot());
        map.clip_point(map.point_to_display_point(point, Bias::Right), Bias::Right)
    });

    (trail, {
        let point = offset.to_point(map.buffer_snapshot());
        map.clip_point(map.point_to_display_point(point, Bias::Right), Bias::Right)
    })
}

pub fn find_boundary(
    map: &DisplaySnapshot,
    from: DisplayPoint,
    find_range: FindRange,
    is_boundary: &mut dyn FnMut(char, char) -> bool,
) -> DisplayPoint {
    find_boundary_point(map, from, find_range, is_boundary, false)
}

pub fn find_boundary_exclusive(
    map: &DisplaySnapshot,
    from: DisplayPoint,
    find_range: FindRange,
    is_boundary: &mut dyn FnMut(char, char) -> bool,
) -> DisplayPoint {
    find_boundary_point(map, from, find_range, is_boundary, true)
}

/// Returns an iterator over the characters following a given offset in the [`DisplaySnapshot`].
/// The returned value also contains a range of the start/end of a returned character in
/// the [`DisplaySnapshot`]. The offsets are relative to the start of a buffer.
pub fn chars_after(
    map: &DisplaySnapshot,
    mut offset: MultiBufferOffset,
) -> impl Iterator<Item = (char, Range<MultiBufferOffset>)> + '_ {
    map.buffer_snapshot().chars_at(offset).map(move |ch| {
        let before = offset;
        offset += ch.len_utf8();
        (ch, before..offset)
    })
}

/// Returns a reverse iterator over the characters following a given offset in the [`DisplaySnapshot`].
/// The returned value also contains a range of the start/end of a returned character in
/// the [`DisplaySnapshot`]. The offsets are relative to the start of a buffer.
pub fn chars_before(
    map: &DisplaySnapshot,
    mut offset: MultiBufferOffset,
) -> impl Iterator<Item = (char, Range<MultiBufferOffset>)> + '_ {
    map.buffer_snapshot()
        .reversed_chars_at(offset)
        .map(move |ch| {
            let after = offset;
            offset -= ch.len_utf8();
            (ch, offset..after)
        })
}

/// Returns a list of lines (represented as a [`DisplayPoint`] range) contained
/// within a passed range.
///
/// The line ranges are **always* going to be in bounds of a requested range, which means that
/// the first and the last lines might not necessarily represent the
/// full range of a logical line (as their `.start`/`.end` values are clipped to those of a passed in range).
pub fn split_display_range_by_lines(
    map: &DisplaySnapshot,
    range: Range<DisplayPoint>,
) -> Vec<Range<DisplayPoint>> {
    let mut result = Vec::new();

    let mut start = range.start;
    // Loop over all the covered rows until the one containing the range end
    for row in range.start.row().0..range.end.row().0 {
        let row_end_column = map.line_len(DisplayRow(row));
        let end = map.clip_point(
            DisplayPoint::new(DisplayRow(row), row_end_column),
            Bias::Left,
        );
        if start != end {
            result.push(start..end);
        }
        start = map.clip_point(DisplayPoint::new(DisplayRow(row + 1), 0), Bias::Left);
    }

    // Add the final range from the start of the last end to the original range end.
    result.push(start..range.end);

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Buffer, DisplayMap, DisplayRow, FoldPlaceholder, MultiBuffer,
        inlays::Inlay,
        test::{editor_test_context::EditorTestContext, marked_display_snapshot},
    };
    use gpui::{AppContext as _, font, px};
    use language::Capability;
    use multi_buffer::PathKey;
    use project::project_settings::DiagnosticSeverity;
    use settings::SettingsStore;
    use util::post_inc;

    #[derive(Clone, Copy, Debug)]
    enum WordMovement {
        PreviousStart,
        NextEnd,
    }

    #[gpui::test]
    fn test_word_movement(cx: &mut gpui::App) {
        init_test(cx);

        let cases = [
            (WordMovement::PreviousStart, "    ˇlorˇem"),
            (WordMovement::PreviousStart, "\nlorem\nˇ   ˇipsum"),
            (WordMovement::PreviousStart, "\n\nˇ\nˇ"),
            (WordMovement::PreviousStart, "ˇlorem_ˇipsum"),
            (WordMovement::PreviousStart, " ˇbcΔˇ"),
            (WordMovement::PreviousStart, "foo ˇaˇ bar"),
            (WordMovement::PreviousStart, "foo ˇ..ˇ bar"),
            (WordMovement::PreviousStart, "wordˇ.ˇ"),
            (WordMovement::PreviousStart, "wordˇ...ˇ"),
            (WordMovement::PreviousStart, "wordˇ,;:!?ˇ"),
            (WordMovement::PreviousStart, "wordˇ()[]{}ˇ"),
            (WordMovement::PreviousStart, "wordˇ+-=*/&|^~ˇ"),
            (WordMovement::PreviousStart, "wordˇ\"'`ˇ"),
            (WordMovement::PreviousStart, "wordˇ—…。ˇ"),
            (WordMovement::PreviousStart, "foo ˇ.ˇ bar"),
            (WordMovement::PreviousStart, "foo ˇ...ˇ bar"),
            (WordMovement::PreviousStart, "foo ˇ()[]{}ˇ bar"),
            (WordMovement::PreviousStart, "foo ˇ+-=*/&|^~ˇ bar"),
            (WordMovement::PreviousStart, "foo ˇ\"'`ˇ bar"),
            (WordMovement::PreviousStart, "foo ˇ—…。ˇ bar"),
            (WordMovement::PreviousStart, "foo ˇ@ˇbar"),
            (WordMovement::PreviousStart, "foo ˇ..ˇ.bar"),
            (WordMovement::PreviousStart, "foo @ˇbarˇ baz"),
            (WordMovement::PreviousStart, "foo @ˇbˇar"),
            (WordMovement::PreviousStart, "foo ..ˇbarˇ baz"),
            (WordMovement::PreviousStart, ".ˇhelloˇ"),
            (WordMovement::PreviousStart, "@ˇwordˇ"),
            (WordMovement::PreviousStart, "*ˇConnectorˇ"),
            (WordMovement::PreviousStart, "\"ˇwordˇ\""),
            (WordMovement::PreviousStart, "\"expected ˇresultˇ\""),
            (WordMovement::PreviousStart, "\"ˇexpected ˇresult\""),
            (WordMovement::PreviousStart, "\\\"ˇunexpectedˇ\\\""),
            (WordMovement::PreviousStart, "'ˇwordˇ'"),
            (WordMovement::PreviousStart, "`ˇcodeˇ`"),
            (WordMovement::PreviousStart, "(ˇargsˇ)"),
            (WordMovement::PreviousStart, "[ˇitemˇ]"),
            (WordMovement::PreviousStart, "{ˇvalueˇ}"),
            (WordMovement::PreviousStart, "a-b-ˇcˇ"),
            (WordMovement::PreviousStart, "a.b.ˇcˇ"),
            (WordMovement::PreviousStart, "foo.ˇbarˇ"),
            (WordMovement::PreviousStart, "a@ˇbˇ"),
            (WordMovement::PreviousStart, "left::ˇrightˇ"),
            (WordMovement::PreviousStart, "foo/ˇbarˇ"),
            (WordMovement::PreviousStart, "foo->ˇbarˇ"),
            (WordMovement::PreviousStart, "foo&&ˇbarˇ"),
            (WordMovement::PreviousStart, "func(ˇargsˇ)"),
            (WordMovement::PreviousStart, "map[string]ˇboolˇ"),
            (WordMovement::PreviousStart, "if (foo.ˇbarˇ)"),
            (WordMovement::PreviousStart, "[2001:4860:4860::8888ˇ] ˇ"),
            (WordMovement::NextEnd, "    lorˇemˇ"),
            (WordMovement::NextEnd, "loremˇ    ipsumˇ"),
            (WordMovement::NextEnd, "\nˇ\nˇ\n\n"),
            (WordMovement::NextEnd, "loremˇ_ipsumˇ"),
            (WordMovement::NextEnd, " ˇbcΔˇ"),
            (WordMovement::NextEnd, "foo ˇaˇ bar"),
            (WordMovement::NextEnd, "foo ˇ..ˇ bar"),
            (WordMovement::NextEnd, "wordˇ.ˇ"),
            (WordMovement::NextEnd, "wordˇ...ˇ"),
            (WordMovement::NextEnd, "wordˇ,;:!?ˇ"),
            (WordMovement::NextEnd, "wordˇ()[]{}ˇ"),
            (WordMovement::NextEnd, "wordˇ+-=*/&|^~ˇ"),
            (WordMovement::NextEnd, "wordˇ\"'`ˇ"),
            (WordMovement::NextEnd, "wordˇ—…。ˇ"),
            (WordMovement::NextEnd, "foo ˇ.ˇ bar"),
            (WordMovement::NextEnd, "foo ˇ...ˇ bar"),
            (WordMovement::NextEnd, "foo ˇ()[]{}ˇ bar"),
            (WordMovement::NextEnd, "foo ˇ+-=*/&|^~ˇ bar"),
            (WordMovement::NextEnd, "foo ˇ\"'`ˇ bar"),
            (WordMovement::NextEnd, "foo ˇ—…。ˇ bar"),
            (WordMovement::NextEnd, "ˇ.ˇhello"),
            (WordMovement::NextEnd, "ˇ@ˇword"),
            (WordMovement::NextEnd, "ˇ*ˇConnector"),
            (WordMovement::NextEnd, "ˇ\"ˇword\""),
            (WordMovement::NextEnd, "\"ˇexpectedˇ result\""),
            (WordMovement::NextEnd, "ˇ\\\"ˇunexpected\\\""),
            (WordMovement::NextEnd, "ˇ'ˇword'"),
            (WordMovement::NextEnd, "ˇ`ˇcode`"),
            (WordMovement::NextEnd, "ˇ(ˇargs)"),
            (WordMovement::NextEnd, "ˇ[ˇitem]"),
            (WordMovement::NextEnd, "ˇ{ˇvalue}"),
            (WordMovement::NextEnd, "display_pointsˇ[ˇ0]"),
            (WordMovement::NextEnd, "fooˇ.ˇ bar"),
            (WordMovement::NextEnd, "foo ˇ@ˇbar baz"),
            (WordMovement::NextEnd, "foo.ˇ..ˇbar"),
            (WordMovement::NextEnd, "aˇ-ˇb-c"),
            (WordMovement::NextEnd, "aˇ.ˇb.c"),
            (WordMovement::NextEnd, "aˇ@ˇb"),
            (WordMovement::NextEnd, "leftˇ::ˇright"),
            (WordMovement::NextEnd, "fooˇ/ˇbar"),
            (WordMovement::NextEnd, "fooˇ->ˇbar"),
            (WordMovement::NextEnd, "fooˇ&&ˇbar"),
            (WordMovement::NextEnd, "funcˇ(ˇargs)"),
            (WordMovement::NextEnd, "map[stringˇ]ˇbool"),
            (WordMovement::NextEnd, "if ˇ(ˇfoo.bar)"),
            (WordMovement::NextEnd, "[2001:4860:4860::8888ˇ]ˇ "),
        ];

        for (movement, marked_text) in cases {
            let (snapshot, display_points) = marked_display_snapshot(marked_text, cx);
            assert_eq!(display_points.len(), 2, "{marked_text:?}");
            let (start, expected) = match movement {
                WordMovement::PreviousStart => (display_points[1], display_points[0]),
                WordMovement::NextEnd => (display_points[0], display_points[1]),
            };
            let actual = match movement {
                WordMovement::PreviousStart => previous_word_start(&snapshot, start, false),
                WordMovement::NextEnd => next_word_end(&snapshot, start, false),
            };
            assert_eq!(actual, expected, "{movement:?} failed for {marked_text:?}");
        }
    }

    #[gpui::test]
    fn test_previous_subword_start(cx: &mut gpui::App) {
        init_test(cx);

        fn assert(marked_text: &str, cx: &mut gpui::App) {
            let (snapshot, display_points) = marked_display_snapshot(marked_text, cx);
            assert_eq!(
                previous_subword_start(&snapshot, display_points[1]),
                display_points[0]
            );
        }

        // Subword boundaries are respected
        assert("loremˇ_ˇipsum", cx);
        assert("lorem_ˇipsumˇ", cx);
        assert("ˇloremˇ_ipsum", cx);
        assert("lorem_ˇipsumˇ_dolor", cx);
        assert("loremˇIpˇsum", cx);
        assert("loremˇIpsumˇ", cx);

        // Word boundaries are still respected
        assert("\nˇ   ˇlorem", cx);
        assert("    ˇloremˇ", cx);
        assert("    ˇlorˇem", cx);
        assert("\nlorem\nˇ   ˇipsum", cx);
        assert("\n\nˇ\nˇ", cx);
        assert("    ˇlorem  ˇipsum", cx);
        assert("loremˇ-ˇipsum", cx);
        assert("loremˇ-#$@ˇipsum", cx);
        assert(" ˇdefγˇ", cx);
        assert(" bcˇΔˇ", cx);
        assert(" ˇbcδˇ", cx);
        assert(" abˇ——ˇcd", cx);
    }

    #[gpui::test]
    fn test_find_preceding_boundary(cx: &mut gpui::App) {
        init_test(cx);

        fn assert(
            marked_text: &str,
            cx: &mut gpui::App,
            is_boundary: &mut dyn FnMut(char, char) -> bool,
        ) {
            let (snapshot, display_points) = marked_display_snapshot(marked_text, cx);
            assert_eq!(
                find_preceding_boundary_display_point(
                    &snapshot,
                    display_points[1],
                    FindRange::MultiLine,
                    is_boundary
                ),
                display_points[0]
            );
        }

        assert("abcˇdef\ngh\nijˇk", cx, &mut |left, right| {
            left == 'c' && right == 'd'
        });
        assert("abcdef\nˇgh\nijˇk", cx, &mut |left, right| {
            left == '\n' && right == 'g'
        });
        let mut line_count = 0;
        assert("abcdef\nˇgh\nijˇk", cx, &mut |left, _| {
            if left == '\n' {
                line_count += 1;
                line_count == 2
            } else {
                false
            }
        });
    }

    #[gpui::test]
    fn test_find_preceding_boundary_with_inlays(cx: &mut gpui::App) {
        init_test(cx);

        let input_text = "abcdefghijklmnopqrstuvwxys";
        let font = font("Helvetica");
        let font_size = px(14.0);
        let buffer = MultiBuffer::build_simple(input_text, cx);
        let buffer_snapshot = buffer.read(cx).snapshot(cx);

        let display_map = cx.new(|cx| {
            DisplayMap::new(
                buffer,
                font,
                font_size,
                None,
                1,
                1,
                FoldPlaceholder::test(),
                DiagnosticSeverity::Warning,
                cx,
            )
        });

        // add all kinds of inlays between two word boundaries: we should be able to cross them all, when looking for another boundary
        let mut id = 0;
        let inlays = (0..buffer_snapshot.len().0)
            .flat_map(|offset| {
                let offset = MultiBufferOffset(offset);
                [
                    Inlay::edit_prediction(
                        post_inc(&mut id),
                        buffer_snapshot.anchor_before(offset),
                        "test",
                    ),
                    Inlay::edit_prediction(
                        post_inc(&mut id),
                        buffer_snapshot.anchor_after(offset),
                        "test",
                    ),
                    Inlay::mock_hint(
                        post_inc(&mut id),
                        buffer_snapshot.anchor_before(offset),
                        "test",
                    ),
                    Inlay::mock_hint(
                        post_inc(&mut id),
                        buffer_snapshot.anchor_after(offset),
                        "test",
                    ),
                ]
            })
            .collect();
        let snapshot = display_map.update(cx, |map, cx| {
            map.splice_inlays(&[], inlays, cx);
            map.snapshot(cx)
        });

        assert_eq!(
            find_preceding_boundary_display_point(
                &snapshot,
                buffer_snapshot.len().to_display_point(&snapshot),
                FindRange::MultiLine,
                &mut |left, _| left == 'e',
            ),
            snapshot
                .buffer_snapshot()
                .offset_to_point(MultiBufferOffset(5))
                .to_display_point(&snapshot),
            "Should not stop at inlays when looking for boundaries"
        );
    }

    #[gpui::test]
    fn test_next_subword_end(cx: &mut gpui::App) {
        init_test(cx);

        fn assert(marked_text: &str, cx: &mut gpui::App) {
            let (snapshot, display_points) = marked_display_snapshot(marked_text, cx);
            assert_eq!(
                next_subword_end(&snapshot, display_points[0]),
                display_points[1]
            );
        }

        // Subword boundaries are respected
        assert("loremˇ_ˇipsum", cx);
        assert("ˇloremˇ_ipsum", cx);
        assert("loremˇ_ˇipsum", cx);
        assert("lorem_ˇipsumˇ_dolor", cx);
        assert("loˇremˇIpsum", cx);
        assert("loremˇIpsumˇDolor", cx);

        // Word boundaries are still respected
        assert("\nˇ   loremˇ", cx);
        assert("    ˇloremˇ", cx);
        assert("    lorˇemˇ", cx);
        assert("    loremˇ    ˇ\nipsum\n", cx);
        assert("\nˇ\nˇ\n\n", cx);
        assert("loremˇ    ipsumˇ   ", cx);
        assert("loremˇ-ˇipsum", cx);
        assert("loremˇ#$@-ˇipsum", cx);
        assert("loremˇ_ˇipsum", cx);
        assert(" ˇbcˇΔ", cx);
        assert(" abˇ——ˇcd", cx);
    }

    #[gpui::test]
    fn test_find_boundary(cx: &mut gpui::App) {
        init_test(cx);

        fn assert(
            marked_text: &str,
            cx: &mut gpui::App,
            is_boundary: &mut dyn FnMut(char, char) -> bool,
        ) {
            let (snapshot, display_points) = marked_display_snapshot(marked_text, cx);
            assert_eq!(
                find_boundary(
                    &snapshot,
                    display_points[0],
                    FindRange::MultiLine,
                    is_boundary,
                ),
                display_points[1]
            );
        }

        assert("abcˇdef\ngh\nijˇk", cx, &mut |left, right| {
            left == 'j' && right == 'k'
        });
        assert("abˇcdef\ngh\nˇijk", cx, &mut |left, right| {
            left == '\n' && right == 'i'
        });
        let mut line_count = 0;
        assert("abcˇdef\ngh\nˇijk", cx, &mut |left, _| {
            if left == '\n' {
                line_count += 1;
                line_count == 2
            } else {
                false
            }
        });
    }

    #[gpui::test]
    async fn test_move_up_and_down_with_excerpts(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            init_test(cx);
        });

        let mut cx = EditorTestContext::new(cx).await;
        let editor = cx.editor.clone();
        let window = cx.window;
        _ = cx.update_window(window, |_, window, cx| {
            let text_layout_details =
                editor.update(cx, |editor, cx| editor.text_layout_details(window, cx));

            let font = font("Helvetica");

            let buffer = cx.new(|cx| Buffer::local("abc\ndefg\na\na\na\nhijkl\nmn", cx));
            let multibuffer = cx.new(|cx| {
                let mut multibuffer = MultiBuffer::new(Capability::ReadWrite);
                multibuffer.set_excerpts_for_path(
                    PathKey::sorted(0),
                    buffer.clone(),
                    [
                        Point::new(0, 0)..Point::new(1, 4),
                        Point::new(5, 0)..Point::new(6, 2),
                    ],
                    0,
                    cx,
                );
                multibuffer
            });
            let display_map = cx.new(|cx| {
                DisplayMap::new(
                    multibuffer,
                    font,
                    px(14.0),
                    None,
                    0,
                    1,
                    FoldPlaceholder::test(),
                    DiagnosticSeverity::Warning,
                    cx,
                )
            });
            let snapshot = display_map.update(cx, |map, cx| map.snapshot(cx));

            assert_eq!(snapshot.text(), "abc\ndefg\n\nhijkl\nmn");

            let col_2_x = snapshot
                .x_for_display_point(DisplayPoint::new(DisplayRow(0), 2), &text_layout_details);

            // Can't move up into the first excerpt's header
            assert_eq!(
                up(
                    &snapshot,
                    DisplayPoint::new(DisplayRow(0), 2),
                    SelectionGoal::HorizontalPosition(f64::from(col_2_x)),
                    false,
                    &text_layout_details
                ),
                (
                    DisplayPoint::new(DisplayRow(0), 0),
                    SelectionGoal::HorizontalPosition(f64::from(col_2_x)),
                ),
            );
            assert_eq!(
                up(
                    &snapshot,
                    DisplayPoint::new(DisplayRow(0), 0),
                    SelectionGoal::None,
                    false,
                    &text_layout_details
                ),
                (
                    DisplayPoint::new(DisplayRow(0), 0),
                    SelectionGoal::HorizontalPosition(0.0),
                ),
            );

            let col_4_x = snapshot
                .x_for_display_point(DisplayPoint::new(DisplayRow(1), 4), &text_layout_details);

            // Move up and down within first excerpt
            assert_eq!(
                up(
                    &snapshot,
                    DisplayPoint::new(DisplayRow(1), 4),
                    SelectionGoal::HorizontalPosition(col_4_x.into()),
                    false,
                    &text_layout_details
                ),
                (
                    DisplayPoint::new(DisplayRow(0), 3),
                    SelectionGoal::HorizontalPosition(col_4_x.into())
                ),
            );
            assert_eq!(
                down(
                    &snapshot,
                    DisplayPoint::new(DisplayRow(0), 3),
                    SelectionGoal::HorizontalPosition(col_4_x.into()),
                    false,
                    &text_layout_details
                ),
                (
                    DisplayPoint::new(DisplayRow(1), 4),
                    SelectionGoal::HorizontalPosition(col_4_x.into())
                ),
            );

            let col_5_x = snapshot
                .x_for_display_point(DisplayPoint::new(DisplayRow(3), 5), &text_layout_details);

            // Move up and down across second excerpt's header
            assert_eq!(
                up(
                    &snapshot,
                    DisplayPoint::new(DisplayRow(3), 5),
                    SelectionGoal::HorizontalPosition(col_5_x.into()),
                    false,
                    &text_layout_details
                ),
                (
                    DisplayPoint::new(DisplayRow(1), 4),
                    SelectionGoal::HorizontalPosition(col_5_x.into())
                ),
            );
            assert_eq!(
                down(
                    &snapshot,
                    DisplayPoint::new(DisplayRow(1), 4),
                    SelectionGoal::HorizontalPosition(col_5_x.into()),
                    false,
                    &text_layout_details
                ),
                (
                    DisplayPoint::new(DisplayRow(3), 5),
                    SelectionGoal::HorizontalPosition(col_5_x.into())
                ),
            );

            let max_point_x = snapshot
                .x_for_display_point(DisplayPoint::new(DisplayRow(4), 2), &text_layout_details);

            // Can't move down off the end, and attempting to do so leaves the selection goal unchanged
            assert_eq!(
                down(
                    &snapshot,
                    DisplayPoint::new(DisplayRow(4), 0),
                    SelectionGoal::HorizontalPosition(0.0),
                    false,
                    &text_layout_details
                ),
                (
                    DisplayPoint::new(DisplayRow(4), 2),
                    SelectionGoal::HorizontalPosition(0.0)
                ),
            );
            assert_eq!(
                down(
                    &snapshot,
                    DisplayPoint::new(DisplayRow(4), 2),
                    SelectionGoal::HorizontalPosition(max_point_x.into()),
                    false,
                    &text_layout_details
                ),
                (
                    DisplayPoint::new(DisplayRow(4), 2),
                    SelectionGoal::HorizontalPosition(max_point_x.into())
                ),
            );
        });
    }

    #[gpui::test]
    fn test_word_movement_over_folds(cx: &mut gpui::App) {
        use crate::display_map::Crease;

        init_test(cx);

        // Simulate a mention: `hello [@file.txt](file:///path) world`
        // The fold covers `[@file.txt](file:///path)` and is replaced by "⋯".
        // Display text: `hello ⋯ world`
        let buffer_text = "hello [@file.txt](file:///path) world";
        let buffer = MultiBuffer::build_simple(buffer_text, cx);
        let font = font("Helvetica");
        let display_map = cx.new(|cx| {
            DisplayMap::new(
                buffer,
                font,
                px(14.0),
                None,
                0,
                1,
                FoldPlaceholder::test(),
                DiagnosticSeverity::Warning,
                cx,
            )
        });
        display_map.update(cx, |map, cx| {
            // Fold the `[@file.txt](file:///path)` range (bytes 6..31)
            map.fold(
                vec![Crease::simple(
                    Point::new(0, 6)..Point::new(0, 31),
                    FoldPlaceholder::test(),
                )],
                cx,
            );
        });
        let snapshot = display_map.update(cx, |map, cx| map.snapshot(cx));

        // "hello " (6 bytes) + "⋯" (3 bytes) + " world" (6 bytes) = "hello ⋯ world"
        assert_eq!(snapshot.text(), "hello ⋯ world");

        // Ctrl+Right from before fold ("hello |⋯ world") should skip past the fold.
        // Cursor at column 6 = start of fold.
        let before_fold = DisplayPoint::new(DisplayRow(0), 6);
        let after_fold = next_word_end(&snapshot, before_fold, false);
        // Should land past the fold, not get stuck at fold start.
        assert!(
            after_fold > before_fold,
            "next_word_end should move past the fold: got {:?}, started at {:?}",
            after_fold,
            before_fold
        );

        // Ctrl+Right from "hello" should jump past "hello" to the fold or past it.
        let at_start = DisplayPoint::new(DisplayRow(0), 0);
        let after_hello = next_word_end(&snapshot, at_start, false);
        assert_eq!(
            after_hello,
            DisplayPoint::new(DisplayRow(0), 5),
            "next_word_end from start should land at end of 'hello'"
        );

        // Ctrl+Left from after fold should move to before the fold.
        // "⋯" ends at column 9. " world" starts at 9. Column 15 = end of "world".
        let after_world = DisplayPoint::new(DisplayRow(0), 15);
        let before_world = previous_word_start(&snapshot, after_world, false);
        assert_eq!(
            before_world,
            DisplayPoint::new(DisplayRow(0), 10),
            "previous_word_start from end should land at start of 'world'"
        );

        // Ctrl+Left from start of "world" should land before fold.
        let start_of_world = DisplayPoint::new(DisplayRow(0), 10);
        let landed = previous_word_start(&snapshot, start_of_world, false);
        // The fold acts as a word, so we should land at the fold start (column 6).
        assert_eq!(
            landed,
            DisplayPoint::new(DisplayRow(0), 6),
            "previous_word_start from 'world' should land at fold start"
        );

        // End key from start should go to end of line (column 15), not fold start.
        let end_pos = line_end(&snapshot, at_start, false);
        assert_eq!(
            end_pos,
            DisplayPoint::new(DisplayRow(0), 15),
            "line_end should go to actual end of line, not fold start"
        );
    }

    fn init_test(cx: &mut gpui::App) {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        crate::init(cx);
    }
}
