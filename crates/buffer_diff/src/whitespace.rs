use crate::{
    hunk::{HunkSink, InternalDiffHunk, ResolvedDiffOptions, build_internal_hunk},
    row_alignment::{RowAlignment, RowKind, align_rows, line_offsets},
};
use language::language_settings::WhitespaceDiffMode;
use rope::Rope;
use std::ops::Range;
use sum_tree::SumTree;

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
    /// See [`RowAlignment::regrouped_blocks`].
    pub(super) regrouped_hunks: SumTree<InternalDiffHunk>,
}

pub(super) fn compute_whitespace_and_alignment_hunks(
    diff_base: &str,
    diff_base_rope: &Rope,
    buffer: &text::BufferSnapshot,
    diff_options: &ResolvedDiffOptions,
) -> WhitespaceModeDiff {
    let buffer_text = buffer.as_rope().to_string();
    let mode = diff_options.settings.whitespace_diff_mode;
    let word_diff_options = diff_options.word_diff_options();
    let RowAlignment {
        entries,
        regrouped_blocks,
    } = align_rows(
        diff_base,
        &buffer_text,
        mode,
        diff_options.language_scope.clone(),
    );
    if mode != WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines {
        let mut sink = HunkSink::new(
            diff_base,
            diff_base_rope,
            buffer,
            word_diff_options.as_ref(),
        );
        for entry in entries {
            sink.process_change(entry.base_rows, entry.buffer_rows);
        }
        let mut tree = SumTree::new(buffer);
        for hunk in sink.finish() {
            tree.push(hunk, buffer);
        }
        return WhitespaceModeDiff {
            mode,
            whitespace_hunks: tree.clone(),
            alignment_hunks: tree,
            regrouped_hunks: SumTree::new(buffer),
        };
    }

    let old_line_offsets = line_offsets(diff_base);
    let new_line_offsets = line_offsets(&buffer_text);
    let byte_ranges = |base_rows: &Range<u32>, buffer_rows: &Range<u32>| {
        (
            old_line_offsets[base_rows.start as usize]..old_line_offsets[base_rows.end as usize],
            new_line_offsets[buffer_rows.start as usize]
                ..new_line_offsets[buffer_rows.end as usize],
        )
    };
    let rows_hunk = |old_bytes: Range<usize>, new_bytes: Range<usize>| {
        let start_point = buffer.offset_to_point(new_bytes.start);
        let end_point = buffer.offset_to_point(new_bytes.end);
        InternalDiffHunk {
            buffer_range: buffer.anchor_before(start_point)..buffer.anchor_before(end_point),
            diff_base_byte_range: old_bytes.clone(),
            diff_base_point_range: diff_base_rope.offset_to_point(old_bytes.start)
                ..diff_base_rope.offset_to_point(old_bytes.end),
            base_word_diffs: Vec::default(),
            buffer_word_diffs: Vec::default(),
        }
    };
    let mut whitespace_tree = SumTree::new(buffer);
    let mut alignment_tree = SumTree::new(buffer);
    for entry in entries {
        let (old_bytes, new_bytes) = byte_ranges(&entry.base_rows, &entry.buffer_rows);

        let hunk = match entry.kind {
            RowKind::Visible => {
                whitespace_tree.push(
                    build_internal_hunk(
                        old_bytes.clone(),
                        entry.base_rows.len(),
                        entry.buffer_rows.clone(),
                        diff_base_rope,
                        buffer,
                        word_diff_options.as_ref(),
                        true,
                    ),
                    buffer,
                );
                build_internal_hunk(
                    old_bytes,
                    entry.base_rows.len(),
                    entry.buffer_rows,
                    diff_base_rope,
                    buffer,
                    None,
                    true,
                )
            }
            RowKind::Equivalent => rows_hunk(old_bytes, new_bytes),
        };
        alignment_tree.push(hunk, buffer);
    }
    let mut regrouped_tree = SumTree::new(buffer);
    for (base_rows, buffer_rows) in &regrouped_blocks {
        let (old_bytes, new_bytes) = byte_ranges(base_rows, buffer_rows);
        regrouped_tree.push(rows_hunk(old_bytes, new_bytes), buffer);
    }

    WhitespaceModeDiff {
        mode,
        whitespace_hunks: whitespace_tree,
        alignment_hunks: alignment_tree,
        regrouped_hunks: regrouped_tree,
    }
}
