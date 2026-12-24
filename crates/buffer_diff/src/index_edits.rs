use crate::{
    diff_projection,
    hunk::{
        DiffHunk, DiffHunkSecondaryStatus, DiffHunkSummary, InternalDiffHunk, PendingHunk,
        PendingSense, ViewParts, ranges_overlap,
    },
};
use language::{is_horizontal_whitespace, language_settings::WhitespaceDiffMode};
use rope::Rope;
use std::{ops::Range, sync::Arc};
use sum_tree::SumTree;
use text::{Anchor, Bias, OffsetRangeExt as _, Point, ToOffset as _};

pub(crate) fn compute_uncommitted_index_edits(
    uncommitted: ViewParts<'_>,
    unstaged: ViewParts<'_>,
    stage: bool,
    hunks: &[DiffHunk],
    buffer: &text::BufferSnapshot,
    file_exists: bool,
) -> (Option<Vec<(Range<usize>, Arc<str>)>>, Vec<PendingHunk>) {
    let head_text = uncommitted
        .base_text_exists
        .then(|| uncommitted.base_text.as_rope().clone());
    let index_text = unstaged
        .base_text_exists
        .then(|| unstaged.base_text.as_rope().clone());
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
                || (!stage && hunk.secondary_status == DiffHunkSecondaryStatus::HasSecondaryHunk))
        })
        .peekable();

    if uncommitted.mode != WhitespaceDiffMode::None {
        let (edits, pending) = whitespace_index_edits(
            uncommitted,
            unstaged,
            buffer,
            stage,
            hunks_iter,
            &head_text,
            &index_text,
        );
        return (Some(edits), pending);
    }

    let mut unstaged_hunk_cursor = unstaged.exact_hunks.cursor::<DiffHunkSummary>(buffer);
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

/// The index edits for the hunks a whitespace mode shows. A shown hunk can
/// cover several exact hunks of the unstaged diff, and the edit widens to
/// all of them so the index never holds half of an exact change. It also
/// widens over the rows the mode treats as equal, such as a call the index
/// holds on one line and the buffer wraps, since the index cannot hold half
/// of those rows either. An Unstage edit widens over such rows of both
/// diffs until neither diff has a block the edit only partly covers, so the
/// HEAD rows it writes and the index rows it replaces line up with the same
/// buffer rows.
fn whitespace_index_edits<'a>(
    uncommitted: ViewParts<'_>,
    unstaged: ViewParts<'_>,
    buffer: &text::BufferSnapshot,
    stage: bool,
    mut hunks_iter: std::iter::Peekable<impl Iterator<Item = &'a DiffHunk>>,
    head_text: &Rope,
    index_text: &Rope,
) -> (Vec<(Range<usize>, Arc<str>)>, Vec<PendingHunk>) {
    let version = buffer.version();
    let sense = PendingSense::SetSecondaryStatus { stage };
    let mut edits = Vec::new();
    let mut pending = Vec::new();
    let mut unstaged_hunk_cursor = unstaged.alignment_hunks.cursor::<DiffHunkSummary>(buffer);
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

            if !stage
                && widen_over_blocks_of_both_diffs(
                    uncommitted,
                    unstaged,
                    &mut buffer_anchor_range,
                    &mut buffer_offset_range,
                    buffer,
                )
            {
                widened_buffer_range = true;
                continue;
            }

            break;
        }

        if !stage && widened_buffer_range {
            let widened_head_range = diff_projection::base_text_range_for_buffer_range(
                uncommitted,
                buffer_anchor_range.clone(),
                buffer,
            );
            head_base_range.start = head_base_range.start.min(widened_head_range.start);
            head_base_range.end = head_base_range.end.max(widened_head_range.end);
        }

        let index_byte_range = diff_projection::base_text_range_for_buffer_range(
            unstaged,
            buffer_anchor_range,
            buffer,
        );
        let mut index_end = index_byte_range.end.min(index_text.len());
        let mut index_start = index_byte_range.start.min(index_end);
        if !stage
            && index_start == index_end
            && buffer_offset_range.is_empty()
            && !head_base_range.is_empty()
            && index_start > 0
        {
            index_start = restored_rows_start(index_text, head_text, &head_base_range, index_start);
            index_end = index_start;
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

    (edits, pending)
}

/// Where rows that unstaging puts back into the index start, when the index holds blank rows right
/// before the place the exact diff names. The rows keep as many blank rows before them as they
/// have in HEAD, as far as the index holds them, and the rest of the blank rows follow them.
fn restored_rows_start(
    index_text: &Rope,
    head_text: &Rope,
    head_base_range: &Range<usize>,
    index_start: usize,
) -> usize {
    let index_blank_row_starts = blank_row_starts_before(index_text, index_start);
    let head_start = head_base_range.start.min(head_text.len());
    let head_blank_row_count = blank_row_starts_before(head_text, head_start).len();
    let blank_rows_after = index_blank_row_starts
        .len()
        .saturating_sub(head_blank_row_count);
    blank_rows_after
        .checked_sub(1)
        .and_then(|nearest| index_blank_row_starts.get(nearest))
        .copied()
        .unwrap_or(index_start)
}

/// The starts of the rows holding only horizontal whitespace that run up to `offset`, nearest
/// first. There are none when `offset` does not start a row.
fn blank_row_starts_before(text: &Rope, offset: usize) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut row = text.offset_to_point(offset).row;
    if offset != text.point_to_offset(Point::new(row, 0)) {
        return starts;
    }
    let mut row_end = offset;
    while row > 0 {
        let previous_row_start = text.point_to_offset(Point::new(row - 1, 0));
        let previous_row_text: String = text.chunks_in_range(previous_row_start..row_end).collect();
        if !previous_row_text
            .trim_end_matches('\n')
            .chars()
            .all(is_horizontal_whitespace)
        {
            break;
        }
        starts.push(previous_row_start);
        row_end = previous_row_start;
        row -= 1;
    }
    starts
}

/// Widens the range over every block of rows either diff lines up as one that the range overlaps,
/// and returns whether it grew.
fn widen_over_blocks_of_both_diffs(
    uncommitted: ViewParts<'_>,
    unstaged: ViewParts<'_>,
    buffer_anchor_range: &mut Range<Anchor>,
    buffer_offset_range: &mut Range<usize>,
    buffer: &text::BufferSnapshot,
) -> bool {
    let mut grew = false;
    for block_hunks in [
        Some(unstaged.alignment_hunks),
        unstaged.regrouped_hunks,
        Some(uncommitted.alignment_hunks),
        uncommitted.regrouped_hunks,
    ]
    .into_iter()
    .flatten()
    {
        grew |= widen_over_overlapping_hunks(
            block_hunks,
            buffer_anchor_range,
            buffer_offset_range,
            buffer,
        );
    }
    grew
}

fn widen_over_overlapping_hunks(
    hunks: &SumTree<InternalDiffHunk>,
    buffer_anchor_range: &mut Range<Anchor>,
    buffer_offset_range: &mut Range<usize>,
    buffer: &text::BufferSnapshot,
) -> bool {
    let search_range = buffer_anchor_range.clone();
    let mut grew = false;
    let filter = |summary: &DiffHunkSummary| {
        let ends_before = summary
            .buffer_range
            .end
            .cmp(&search_range.start, buffer)
            .is_lt();
        let starts_after = summary
            .buffer_range
            .start
            .cmp(&search_range.end, buffer)
            .is_gt();
        !ends_before && !starts_after
    };
    for hunk in hunks.filter::<_, DiffHunkSummary>(buffer, filter) {
        let hunk_offset_range = hunk.buffer_range.to_offset(buffer);
        if !ranges_overlap(&hunk_offset_range, buffer_offset_range) {
            continue;
        }
        if hunk_offset_range.start < buffer_offset_range.start {
            buffer_anchor_range.start = hunk.buffer_range.start;
            buffer_offset_range.start = hunk_offset_range.start;
            grew = true;
        }
        if hunk_offset_range.end > buffer_offset_range.end {
            buffer_anchor_range.end = hunk.buffer_range.end;
            buffer_offset_range.end = hunk_offset_range.end;
            grew = true;
        }
    }
    grew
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

pub(crate) fn unstage_staged_hunks(
    staged: ViewParts<'_>,
    hunks: &[DiffHunk],
    index_buffer: &text::BufferSnapshot,
) -> Option<Vec<(Range<usize>, Arc<str>)>> {
    // With no HEAD, the whole file is one staged addition; unstaging it
    // removes the file from the index entirely.
    if !staged.base_text_exists {
        return None;
    }
    let head_text = staged.base_text.as_rope();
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
