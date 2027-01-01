use imara_diff::{
    Algorithm, Diff, Hunk, IndentHeuristic, IndentLevel, InternedInput, sources::lines,
};
use language::{
    HORIZONTAL_WHITESPACE, LanguageScope, ignore_whitespace_and_empty_lines_tokens,
    ignore_whitespace_tokens, language_settings::WhitespaceDiffMode,
    move_token_hunks_to_whole_lines,
};
use std::{collections::HashSet, ops::Range};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowKind {
    /// A change the view shows and that actions act on.
    Visible,
    /// Rows the mode treats as equal although the two sides hold a different
    /// number of them, such as a removed blank line or a reflowed call.
    Equivalent,
}

/// Rows of the base text and of the buffer that one whitespace mode lines up with each other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AlignedRows {
    pub(crate) base_rows: Range<u32>,
    pub(crate) buffer_rows: Range<u32>,
    pub(crate) kind: RowKind,
}

/// How a whitespace mode lines up the rows of the base text and the buffer.
pub(crate) struct RowAlignment {
    /// The entries in row order. Rows between two entries map one to one, whether or not their
    /// bytes are equal. Only the mode that also ignores empty lines produces equivalent entries.
    pub(crate) entries: Vec<AlignedRows>,
    /// Blocks of rows between the entries, in row order, that hold as many rows on each side but
    /// break their lines between different tokens, such as a call wrapped at another comma. Their
    /// rows map one to one like other rows between entries, but a row's tokens lie on more than
    /// one row of the other side, so an index edit has to take such a block whole. Only the mode
    /// that also ignores empty lines produces them.
    pub(crate) regrouped_blocks: Vec<(Range<u32>, Range<u32>)>,
}

pub(crate) fn align_rows(
    base_text: &str,
    buffer_text: &str,
    mode: WhitespaceDiffMode,
    language_scope: Option<LanguageScope>,
) -> RowAlignment {
    let mut regrouped_blocks = Vec::new();
    let mut entries = match mode {
        WhitespaceDiffMode::None => Vec::new(),
        WhitespaceDiffMode::TrimWhitespace => {
            let mut input = InternedInput::default();
            input.update_before(lines(base_text).map(|line| {
                line.trim_end_matches('\n')
                    .trim_matches(HORIZONTAL_WHITESPACE)
            }));
            input.update_after(lines(buffer_text).map(|line| {
                line.trim_end_matches('\n')
                    .trim_matches(HORIZONTAL_WHITESPACE)
            }));
            let mut diff = Diff::compute(Algorithm::Histogram, &input);
            diff.postprocess_lines(&input);
            visible_entries(&diff)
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
                scope: Option<LanguageScope>,
            ) -> NormalizedLine<'a> {
                NormalizedLine {
                    raw: line,
                    tokens: ignore_whitespace_tokens(line.trim_end_matches('\n'), scope)
                        .into_iter()
                        .map(|(token, _)| token)
                        .collect(),
                }
            }

            let mut input = InternedInput::default();
            input.update_before(
                lines(base_text).map(|line| normalize_line(line, language_scope.clone())),
            );
            input.update_after(
                lines(buffer_text).map(|line| normalize_line(line, language_scope.clone())),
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
            visible_entries(&diff)
        }
        WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines => align_rows_ignoring_empty_lines(
            base_text,
            buffer_text,
            language_scope,
            &mut regrouped_blocks,
        ),
    };
    include_last_line_without_final_newline(
        &mut entries,
        &mut regrouped_blocks,
        base_text,
        buffer_text,
    );
    RowAlignment {
        entries,
        regrouped_blocks,
    }
}

/// Extends the entry that reaches both texts' ends over a side's last line when that side has no
/// final newline and the entry holds none of its rows. That entry would otherwise start right
/// after the line, where no line break follows, and Stage, Unstage or Restore would write the
/// other side's rows onto the end of it.
fn include_last_line_without_final_newline(
    entries: &mut Vec<AlignedRows>,
    regrouped_blocks: &mut Vec<(Range<u32>, Range<u32>)>,
    base_text: &str,
    buffer_text: &str,
) {
    let base_row_count = line_offsets(base_text).len().saturating_sub(1) as u32;
    let buffer_row_count = line_offsets(buffer_text).len().saturating_sub(1) as u32;
    let base_lacks_final_newline = !base_text.is_empty() && !base_text.ends_with('\n');
    let buffer_lacks_final_newline = !buffer_text.is_empty() && !buffer_text.ends_with('\n');
    if entries.last().is_none_or(|last| {
        last.base_rows.end != base_row_count || last.buffer_rows.end != buffer_row_count
    }) {
        return;
    }
    while let Some(last) = entries.last() {
        let needs_last_line = (base_lacks_final_newline && last.base_rows.is_empty())
            || (buffer_lacks_final_newline && last.buffer_rows.is_empty());
        if !needs_last_line {
            return;
        }
        let (previous_base_end, previous_buffer_end) = entries
            .len()
            .checked_sub(2)
            .and_then(|index| entries.get(index))
            .map_or((0, 0), |previous| {
                (previous.base_rows.end, previous.buffer_rows.end)
            });
        // Rows between entries pair one to one, so the entry takes the row pair before it, or the
        // whole regrouped block that pair lies in, since that pair's tokens reach the block's other
        // rows. It merges with the entry before it when no row lies between them.
        if last.base_rows.start > previous_base_end && last.buffer_rows.start > previous_buffer_end
        {
            let base_row = last.base_rows.start - 1;
            let buffer_row = last.buffer_rows.start - 1;
            let block_index = regrouped_blocks
                .iter()
                .position(|(base_rows, buffer_rows)| {
                    base_rows.contains(&base_row) && buffer_rows.contains(&buffer_row)
                });
            let (base_start, buffer_start) = match block_index {
                Some(index) => {
                    let (base_rows, buffer_rows) = regrouped_blocks.remove(index);
                    (base_rows.start, buffer_rows.start)
                }
                None => (base_row, buffer_row),
            };
            if let Some(last) = entries.last_mut() {
                last.base_rows.start = base_start;
                last.buffer_rows.start = buffer_start;
            }
            return;
        }
        let Some(last) = entries.pop() else {
            return;
        };
        let Some(previous) = entries.last_mut() else {
            entries.push(last);
            return;
        };
        previous.base_rows.end = last.base_rows.end;
        previous.buffer_rows.end = last.buffer_rows.end;
        if last.kind == RowKind::Visible {
            previous.kind = RowKind::Visible;
        }
    }
}

fn visible_entries(diff: &Diff) -> Vec<AlignedRows> {
    diff.hunks()
        .map(|hunk| AlignedRows {
            base_rows: hunk.before,
            buffer_rows: hunk.after,
            kind: RowKind::Visible,
        })
        .collect()
}

/// The byte offset where each row starts, followed by the text's length.
pub(crate) fn line_offsets(text: &str) -> Vec<usize> {
    let mut offsets = vec![0];
    let mut offset = 0;
    for line in lines(text) {
        offset += line.len();
        offsets.push(offset);
    }
    offsets
}

struct IndexedToken<'a> {
    text: &'a str,
    row: u32,
}

fn index_tokens<'a>(
    tokens: &[(&'a str, Range<usize>)],
    line_offsets: &[usize],
) -> Vec<IndexedToken<'a>> {
    let mut row = 0usize;
    tokens
        .iter()
        .map(|(token, byte_range)| {
            while row + 2 < line_offsets.len() && byte_range.start >= line_offsets[row + 1] {
                row += 1;
            }
            IndexedToken {
                text: token,
                row: row as u32,
            }
        })
        .collect()
}

fn push_equivalent_rows(
    entries: &mut Vec<AlignedRows>,
    old_rows: Range<u32>,
    new_rows: Range<u32>,
) {
    if old_rows.len() == new_rows.len() {
        return;
    }
    let has_empty_side = old_rows.is_empty() || new_rows.is_empty();
    if let Some(last) = entries.last_mut()
        && last.kind == RowKind::Equivalent
        && (last.base_rows.is_empty() || last.buffer_rows.is_empty()) == has_empty_side
        && (last.base_rows.end >= old_rows.start || last.buffer_rows.end >= new_rows.start)
    {
        last.base_rows.end = last.base_rows.end.max(old_rows.end);
        last.buffer_rows.end = last.buffer_rows.end.max(new_rows.end);
    } else {
        entries.push(AlignedRows {
            base_rows: old_rows,
            buffer_rows: new_rows,
            kind: RowKind::Equivalent,
        });
    }
}

fn push_gap_entries(
    gap_old: Range<u32>,
    gap_new: Range<u32>,
    matched_pairs: &[(usize, usize)],
    pair_index: &mut usize,
    before_tokens: &[IndexedToken],
    after_tokens: &[IndexedToken],
    entries: &mut Vec<AlignedRows>,
    regrouped_blocks: &mut Vec<(Range<u32>, Range<u32>)>,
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

        push_equivalent_rows(
            entries,
            current_old_row..component_old_start,
            current_new_row..component_new_start,
        );
        let component_old_rows = component_old_start..component_old_end;
        let component_new_rows = component_new_start..component_new_end;
        // A component grows past one row only where a row's tokens reach a second row of the
        // other side.
        if component_old_rows.len() > 1 && component_old_rows.len() == component_new_rows.len() {
            regrouped_blocks.push((component_old_rows.clone(), component_new_rows.clone()));
        }
        push_equivalent_rows(entries, component_old_rows, component_new_rows);

        current_old_row = component_old_end;
        current_new_row = component_new_end;
    }

    push_equivalent_rows(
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

/// Rows holding no tokens are invisible to this mode, so a change can sit on
/// either side of such a run and the token diff cannot tell which. The raw line
/// diff, which the index writes and restore must reproduce byte for byte, puts
/// the change after the token-free rows that precede it on the other side.
fn token_free_rows_before(row_has_token: &[bool], row: u32) -> u32 {
    let mut count = 0;
    while count < row && !row_has_token[(row - count - 1) as usize] {
        count += 1;
    }
    count
}

fn token_free_rows_from(row_has_token: &[bool], row: u32) -> u32 {
    let mut count = 0;
    while (row + count) < row_has_token.len() as u32 && !row_has_token[(row + count) as usize] {
        count += 1;
    }
    count
}

fn rows_holding_tokens(tokens: &[IndexedToken<'_>], line_count: u32) -> Vec<bool> {
    let mut row_has_token = vec![false; line_count as usize];
    for token in tokens {
        if let Some(slot) = row_has_token.get_mut(token.row as usize) {
            *slot = true;
        }
    }
    row_has_token
}

/// The row a hunk with nothing on one side anchors itself to. A token diff cannot see a row that
/// holds no tokens, so the row after the last matched token agrees with the line diff only while no
/// blank row, or row holding only spaces and tabs, sits between them. Sliding forward across as
/// many of this side's own token-free rows as the other side had immediately before the change is
/// what makes the two agree, and it is what lets the index edits built from these hunks put HEAD's
/// bytes back where they came from.
fn empty_side_anchor_row(
    own_row_has_token: &[bool],
    other_row_has_token: &[bool],
    other_rows: Option<&Range<u32>>,
    row: u32,
) -> u32 {
    let slide = other_rows
        .map_or(0, |rows| {
            token_free_rows_before(other_row_has_token, rows.start)
        })
        .min(token_free_rows_from(own_row_has_token, row));
    row + slide
}

fn align_rows_ignoring_empty_lines(
    base_text: &str,
    buffer_text: &str,
    language_scope: Option<LanguageScope>,
    regrouped_blocks: &mut Vec<(Range<u32>, Range<u32>)>,
) -> Vec<AlignedRows> {
    let old_line_offsets = line_offsets(base_text);
    let new_line_offsets = line_offsets(buffer_text);
    let old_line_count = old_line_offsets.len().saturating_sub(1) as u32;
    let new_line_count = new_line_offsets.len().saturating_sub(1) as u32;

    let old_tokens = ignore_whitespace_and_empty_lines_tokens(base_text, language_scope.clone());
    let new_tokens = ignore_whitespace_and_empty_lines_tokens(buffer_text, language_scope);
    let before_tokens = index_tokens(&old_tokens, &old_line_offsets);
    let after_tokens = index_tokens(&new_tokens, &new_line_offsets);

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
            let mut token_input = InternedInput::default();
            token_input.update_before(before_tokens.iter().map(|token| token.text));
            token_input.update_after(after_tokens.iter().map(|token| token.text));
            let mut token_diff = Diff::compute(Algorithm::Histogram, &token_input);
            // Among repeated tokens a change has several valid positions, and the staged status of
            // a hunk compares by position where the uncommitted and the unstaged diff put it. Each
            // change therefore slides to its last position, whichever one the diff found. Rows
            // added in the buffer that then move to whole lines still overlap in two diffs that
            // agree on that position, while a removal has no rows there to overlap by.
            token_diff.postprocess_no_heuristic(&token_input);

            let mut token_hunks: Vec<Hunk> = token_diff.hunks().collect();
            move_token_hunks_to_whole_lines(
                &mut token_hunks,
                base_text,
                &old_tokens,
                buffer_text,
                &new_tokens,
            );
            let raw_token_hunks: Vec<_> = token_hunks
                .into_iter()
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
            let old_row_has_token = rows_holding_tokens(&before_tokens, old_line_count);
            let new_row_has_token = rows_holding_tokens(&after_tokens, new_line_count);
            // Whether the last visible hunk is its own closure, which holds
            // until it absorbs another hunk.
            let mut last_hunk_is_closure = false;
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

                // A reflowed block links all of its rows through matched tokens, so every token
                // edit inside it would expand to the whole block again. When the closure of these
                // rows cannot leave the last hunk, merging it would change nothing.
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
                        let anchor = empty_side_anchor_row(
                            &old_row_has_token,
                            &new_row_has_token,
                            new_rows.as_ref(),
                            0,
                        );
                        old_rows = Some(anchor..anchor);
                    } else {
                        let token_start = before_token_range.start as usize;
                        let previous_row = before_tokens[token_start - 1].row;
                        if token_start < before_tokens.len()
                            && before_tokens[token_start].row == previous_row
                        {
                            old_rows = Some(previous_row..(previous_row + 1));
                            expanded_split = true;
                        } else {
                            let anchor = empty_side_anchor_row(
                                &old_row_has_token,
                                &new_row_has_token,
                                new_rows.as_ref(),
                                previous_row + 1,
                            );
                            old_rows = Some(anchor..anchor);
                        }
                    }
                }
                if new_rows.is_none() {
                    if after_token_range.start == 0 {
                        let anchor = empty_side_anchor_row(
                            &new_row_has_token,
                            &old_row_has_token,
                            old_rows.as_ref(),
                            0,
                        );
                        new_rows = Some(anchor..anchor);
                    } else {
                        let token_start = after_token_range.start as usize;
                        let previous_row = after_tokens[token_start - 1].row;
                        if token_start < after_tokens.len()
                            && after_tokens[token_start].row == previous_row
                        {
                            new_rows = Some(previous_row..(previous_row + 1));
                            expanded_split = true;
                        } else {
                            let anchor = empty_side_anchor_row(
                                &new_row_has_token,
                                &old_row_has_token,
                                old_rows.as_ref(),
                                previous_row + 1,
                            );
                            new_rows = Some(anchor..anchor);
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

    let mut entries = Vec::new();
    let mut pair_index = 0usize;
    let mut previous_old_row = 0u32;
    let mut previous_new_row = 0u32;
    for (visible_old_rows, visible_new_rows) in &visible_row_hunks {
        push_gap_entries(
            previous_old_row..visible_old_rows.start,
            previous_new_row..visible_new_rows.start,
            &matched_pairs,
            &mut pair_index,
            &before_tokens,
            &after_tokens,
            &mut entries,
            regrouped_blocks,
        );
        entries.push(AlignedRows {
            base_rows: visible_old_rows.clone(),
            buffer_rows: visible_new_rows.clone(),
            kind: RowKind::Visible,
        });
        previous_old_row = visible_old_rows.end;
        previous_new_row = visible_new_rows.end;
    }
    push_gap_entries(
        previous_old_row..old_line_count,
        previous_new_row..new_line_count,
        &matched_pairs,
        &mut pair_index,
        &before_tokens,
        &after_tokens,
        &mut entries,
        regrouped_blocks,
    );
    entries
}
