use crate::hunk::{
    DiffHunk, DiffHunkSecondaryStatus, DiffHunkSummary, PendingHunk, PendingSense, ViewParts,
};
use rope::Rope;
use std::{ops::Range, sync::Arc};
use text::{Anchor, Bias, OffsetRangeExt as _, ToOffset as _};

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

    let mut unstaged_hunk_cursor = unstaged.hunks.cursor::<DiffHunkSummary>(buffer);
    unstaged_hunk_cursor.next();

    let mut prev_unstaged_hunk_buffer_end = 0;
    let mut prev_unstaged_hunk_base_text_end = 0;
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

    #[cfg(debug_assertions)] // invariants: non-overlapping and sorted
    {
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

    (Some(edits), pending)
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
