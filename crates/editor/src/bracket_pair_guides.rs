//! Vertical and horizontal guides connecting the brackets of a pair.
//!
//! The vertical guide of a pair is drawn at the indentation column of the enclosed
//! code rather than at the column of the opening bracket, so a pair spanning several
//! lines reads as a single outlined block. Horizontal guides connect the brackets
//! themselves to that vertical guide; pairs that close on the line they open are
//! underlined between their brackets instead.
//!
//! Bracket pairs come from the same tree-sitter queries used for bracket
//! colorization, see [`BufferSnapshot::fetch_bracket_ranges`].

use clock::Global;
use collections::{HashMap, HashSet};
use gpui::Context;
use language::{
    BufferId, BufferSnapshot,
    language_settings::{BracketPairGuidesMode, LanguageSettings},
};
use multi_buffer::{MultiBufferOffset, MultiBufferRow, ToPoint as _};
use text::{OffsetRangeExt as _, ToPoint as _};

use crate::{
    Editor,
    display_map::{DisplaySnapshot, ToDisplayPoint as _},
};

/// Upper bound for the per-buffer memoization of bracket pair indentation columns.
///
/// Scrolling through a large file accumulates one entry per bracket pair that has
/// been on screen; clearing the cache once it grows past this bound keeps memory
/// usage in check at the cost of recomputing a few columns.
const MAX_CACHED_MIN_INDENTATIONS: usize = 4096;

/// A guide drawn for a bracket pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BracketPairGuide {
    /// The nesting depth of the pair, used to cycle guide colors.
    pub depth: u32,
    /// Whether a cursor is inside the pair.
    pub active: bool,
    /// The display column at which the vertical guide is drawn, or from which the
    /// underline of a pair closed on a single line starts. Horizontal segments start
    /// at this column too.
    pub column: u32,
    /// The line width of the guide in pixels.
    pub width: u32,
    /// The first and last multi-buffer row covered by the vertical guide (inclusive).
    ///
    /// `None` for pairs closed on the line they open; those are drawn as a single
    /// horizontal segment underlining the pair.
    pub vertical_rows: Option<(MultiBufferRow, MultiBufferRow)>,
    /// Horizontal segments connecting the brackets to the vertical guide, or
    /// underlining a pair closed on a single line.
    pub horizontal_guides: Vec<BracketPairHorizontalGuide>,
}

/// A horizontal segment connecting a bracket to the vertical guide of its pair.
///
/// Segments start at the owning guide's [`BracketPairGuide::column`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BracketPairHorizontalGuide {
    /// The multi-buffer row the segment is drawn on.
    pub row: MultiBufferRow,
    /// Whether the segment is drawn on the top edge of the row.
    pub at_top: bool,
    /// The display column where the segment ends.
    pub end_column: u32,
}

/// Memoizes the indentation column of bracket pairs across frames.
#[derive(Default)]
pub struct BracketPairGuidesState {
    versions: HashMap<BufferId, Global>,
    min_indentations: HashMap<(BufferId, usize, usize, u32), u32>,
}

impl BracketPairGuidesState {
    /// Drops the memoized indentation columns of a buffer once it has changed.
    fn update_version(&mut self, buffer_id: BufferId, version: Global) {
        if self
            .versions
            .get(&buffer_id)
            .is_some_and(|known| *known == version)
        {
            return;
        }
        self.min_indentations
            .retain(|(cached_buffer_id, _, _, _), _| *cached_buffer_id != buffer_id);
        self.versions.insert(buffer_id, version);
    }

    /// Returns the smallest indentation column of the non-blank lines between the
    /// brackets of a pair, or `u32::MAX` when the pair encloses no content lines.
    fn min_indentation(
        &mut self,
        buffer_snapshot: &BufferSnapshot,
        open_offset: usize,
        close_offset: usize,
        open_row: u32,
        close_row: u32,
        tab_size: u32,
    ) -> u32 {
        let key = (
            buffer_snapshot.remote_id(),
            open_offset,
            close_offset,
            tab_size,
        );
        if let Some(&min_indentation) = self.min_indentations.get(&key) {
            return min_indentation;
        }

        let mut min_indentation = u32::MAX;
        for row in open_row.saturating_add(1)..=close_row {
            let indent = buffer_snapshot.line_indent_for_row(row);
            if indent.is_line_blank() {
                continue;
            }
            min_indentation = min_indentation.min(indent.len(tab_size));
        }

        if self.min_indentations.len() >= MAX_CACHED_MIN_INDENTATIONS {
            self.min_indentations.clear();
        }
        self.min_indentations.insert(key, min_indentation);
        min_indentation
    }
}

/// A bracket pair together with the geometry derived from its brackets.
struct BracketPairGeometry {
    depth: u32,
    open_offset: usize,
    close_offset: usize,
    close_end_offset: usize,
    column: u32,
    vertical_rows: Option<(MultiBufferRow, MultiBufferRow)>,
    open_row: MultiBufferRow,
    open_column: u32,
    close_row: MultiBufferRow,
    close_column: u32,
    has_text_before_closing_bracket: bool,
    /// The underline drawn for a pair that closes on the line it opens.
    single_line_underline: Option<BracketPairHorizontalGuide>,
}

impl Editor {
    /// Computes the bracket pair guides visible in the current viewport.
    ///
    /// Returns `None` when bracket pair guides are disabled for every visible
    /// excerpt, allowing the caller to skip layout and painting altogether.
    pub fn bracket_pair_guides(
        &mut self,
        snapshot: &DisplaySnapshot,
        cx: &mut Context<Editor>,
    ) -> Option<Vec<BracketPairGuide>> {
        if !self.mode.is_full() {
            return None;
        }

        let multi_buffer_snapshot = self.buffer().read(cx).snapshot(cx);
        let cursor_offsets = self
            .selections
            .all::<MultiBufferOffset>(snapshot)
            .into_iter()
            .map(|selection| selection.head().0)
            .collect::<Vec<_>>();

        let visible_excerpts = self.visible_buffer_ranges(cx);
        let mut guides = Vec::new();

        for (buffer_snapshot, buffer_range, excerpt_range) in visible_excerpts {
            let Some(buffer) = self.buffer().read(cx).buffer(buffer_snapshot.remote_id()) else {
                continue;
            };
            let language_settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
            let settings = &language_settings.bracket_pair_guides;
            if !settings.is_enabled() {
                continue;
            }

            let bracket_pairs = buffer_snapshot
                .language()
                .map(|language| &language.config().brackets.pairs);

            let buffer_id = buffer_snapshot.remote_id();
            self.bracket_pair_guides_state
                .update_version(buffer_id, buffer_snapshot.version().clone());

            let context = excerpt_range.context.to_offset(&buffer_snapshot);
            let mut geometries = Vec::new();
            let mut seen_pairs: HashSet<(usize, usize)> = HashSet::default();

            for bracket_match in buffer_snapshot
                .fetch_bracket_ranges(buffer_range.start.0..buffer_range.end.0, None)
                .into_values()
                .flatten()
            {
                if !(context.start <= bracket_match.open_range.start
                    && bracket_match.close_range.end <= context.end)
                {
                    continue;
                }

                if !seen_pairs.insert((
                    bracket_match.open_range.start,
                    bracket_match.close_range.start,
                )) {
                    continue;
                }

                // Error recovery can pair up delimiters it inferred rather than found
                // in the text. Guides are only meaningful for actual brackets.
                if bracket_match.open_range.is_empty() || bracket_match.close_range.is_empty() {
                    continue;
                }
                let is_configured_bracket_pair = bracket_pairs.is_some_and(|pairs| {
                    pairs.iter().any(|pair| {
                        buffer_snapshot.contains_str_at(bracket_match.open_range.start, &pair.start)
                            && buffer_snapshot
                                .contains_str_at(bracket_match.close_range.start, &pair.end)
                    })
                });
                if !is_configured_bracket_pair {
                    continue;
                }

                let open_buffer_point = bracket_match.open_range.start.to_point(&buffer_snapshot);
                let close_buffer_point = bracket_match.close_range.start.to_point(&buffer_snapshot);

                let open_anchor = buffer_snapshot
                    .anchor_range_inside(bracket_match.open_range.clone())
                    .start;
                let close_anchor = buffer_snapshot
                    .anchor_range_inside(bracket_match.close_range.clone())
                    .start;
                let (Some(open_anchor), Some(close_anchor)) = (
                    multi_buffer_snapshot.anchor_in_buffer(open_anchor),
                    multi_buffer_snapshot.anchor_in_buffer(close_anchor),
                ) else {
                    continue;
                };

                let open_point = open_anchor.to_point(&multi_buffer_snapshot);
                let close_point = close_anchor.to_point(&multi_buffer_snapshot);
                let open_display_point = open_point.to_display_point(snapshot);
                let close_display_point = close_point.to_display_point(snapshot);
                let open_column = open_display_point.column();
                let close_column = close_display_point.column();
                let depth = bracket_match.color_index.unwrap_or(0) as u32;

                // A pair that closes on the line it opens has no vertical extent.
                // Underline it from the end of the opening bracket to the start of the
                // closing bracket instead.
                if open_buffer_point.row == close_buffer_point.row {
                    let single_line_underline_start =
                        if open_display_point.row() != close_display_point.row() {
                            // Soft-wrapped pair: the underline would need to span display
                            // rows. Keep the pair for active pair resolution but do not
                            // draw it.
                            None
                        } else {
                            let open_end_anchor = buffer_snapshot
                                .anchor_range_inside(bracket_match.open_range.clone())
                                .end;
                            let Some(open_end_anchor) =
                                multi_buffer_snapshot.anchor_in_buffer(open_end_anchor)
                            else {
                                continue;
                            };
                            let open_end_column = open_end_anchor
                                .to_point(&multi_buffer_snapshot)
                                .to_display_point(snapshot)
                                .column();
                            (open_end_column < close_column).then_some(open_end_column)
                        };

                    geometries.push(BracketPairGeometry {
                        depth,
                        open_offset: bracket_match.open_range.start,
                        close_offset: bracket_match.close_range.start,
                        close_end_offset: bracket_match.close_range.end,
                        column: single_line_underline_start.unwrap_or(close_column),
                        vertical_rows: None,
                        open_row: MultiBufferRow(open_point.row),
                        open_column,
                        close_row: MultiBufferRow(close_point.row),
                        close_column,
                        has_text_before_closing_bracket: false,
                        single_line_underline: single_line_underline_start.map(|_| {
                            BracketPairHorizontalGuide {
                                row: MultiBufferRow(open_point.row),
                                at_top: false,
                                end_column: close_column,
                            }
                        }),
                    });
                    continue;
                }

                let min_indentation = self.bracket_pair_guides_state.min_indentation(
                    &buffer_snapshot,
                    bracket_match.open_range.start,
                    bracket_match.close_range.start,
                    open_buffer_point.row,
                    close_buffer_point.row,
                    language_settings.tab_size.get(),
                );
                let column = open_column.min(close_column).min(min_indentation);

                let has_text_before_closing_bracket = buffer_snapshot
                    .line_indent_for_row(close_buffer_point.row)
                    .raw_len()
                    < close_buffer_point.column;
                let last_vertical_row = close_point.row
                    + if has_text_before_closing_bracket {
                        1
                    } else {
                        0
                    };

                // A horizontal segment already joins the bracket to the vertical guide
                // when the guide sits left of the opening bracket, so drawing the
                // vertical on the opening line as well would only run it across the
                // line's code. Keep the opening line only when the bracket itself is
                // aligned with the guide, and fall back to it for pairs with no
                // interior lines so that empty blocks still outline.
                let start_vertical_row = if open_column > column {
                    open_point.row + 1
                } else {
                    open_point.row
                };
                let start_vertical_row = if start_vertical_row >= last_vertical_row {
                    open_point.row
                } else {
                    start_vertical_row
                };
                if last_vertical_row <= start_vertical_row {
                    continue;
                }

                geometries.push(BracketPairGeometry {
                    depth,
                    open_offset: bracket_match.open_range.start,
                    close_offset: bracket_match.close_range.start,
                    close_end_offset: bracket_match.close_range.end,
                    column,
                    vertical_rows: Some((
                        MultiBufferRow(start_vertical_row),
                        MultiBufferRow(last_vertical_row - 1),
                    )),
                    open_row: MultiBufferRow(open_point.row),
                    open_column,
                    close_row: MultiBufferRow(close_point.row),
                    close_column,
                    has_text_before_closing_bracket,
                    single_line_underline: None,
                });
            }

            let active_pairs = innermost_pairs_containing_cursors(&geometries, &cursor_offsets);

            for geometry in geometries {
                let active = active_pairs.contains(&(geometry.open_offset, geometry.close_offset));
                if !active && settings.bracket_pairs == BracketPairGuidesMode::Active {
                    continue;
                }

                let horizontal_guides_enabled = match settings.bracket_pairs_horizontal {
                    BracketPairGuidesMode::Disabled => false,
                    BracketPairGuidesMode::Active => active,
                    BracketPairGuidesMode::All => true,
                };
                let mut horizontal_guides = Vec::new();
                if horizontal_guides_enabled {
                    if let Some(underline) = geometry.single_line_underline {
                        horizontal_guides.push(underline);
                    }
                    if geometry.vertical_rows.is_some() {
                        if geometry.open_column > geometry.column {
                            horizontal_guides.push(BracketPairHorizontalGuide {
                                row: geometry.open_row,
                                at_top: false,
                                end_column: geometry.open_column,
                            });
                        }
                        if geometry.close_column > geometry.column {
                            horizontal_guides.push(BracketPairHorizontalGuide {
                                row: geometry.close_row,
                                at_top: !geometry.has_text_before_closing_bracket,
                                end_column: geometry.close_column,
                            });
                        }
                    }
                }

                // Pairs closed on a single line have no vertical guide, so nothing is
                // drawn when their underline is disabled (e.g. `horizontal: false`).
                if geometry.vertical_rows.is_none() && horizontal_guides.is_empty() {
                    continue;
                }

                guides.push(BracketPairGuide {
                    depth: geometry.depth,
                    active: active && settings.highlight_active_bracket_pair,
                    column: geometry.column,
                    width: if active && settings.highlight_active_bracket_pair {
                        language_settings.indent_guides.active_line_width
                    } else {
                        language_settings.indent_guides.line_width
                    }
                    .clamp(1, 10),
                    vertical_rows: geometry.vertical_rows,
                    horizontal_guides,
                });
            }
        }

        if guides.is_empty() {
            return None;
        }

        // Paint the active pair last so its color wins where guides overlap.
        guides.sort_by_key(|guide| (guide.active, guide.column, guide.depth));
        Some(guides)
    }
}

/// Returns the innermost bracket pair containing each cursor.
fn innermost_pairs_containing_cursors(
    geometries: &[BracketPairGeometry],
    cursor_offsets: &[usize],
) -> HashSet<(usize, usize)> {
    let mut active_pairs = HashSet::default();
    for &cursor_offset in cursor_offsets {
        let innermost = geometries
            .iter()
            .filter(|geometry| {
                geometry.open_offset < cursor_offset && cursor_offset < geometry.close_end_offset
            })
            .max_by_key(|geometry| geometry.open_offset);
        if let Some(innermost) = innermost {
            active_pairs.insert((innermost.open_offset, innermost.close_offset));
        }
    }
    active_pairs
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use std::time::Duration;

    use gpui::{AppContext as _, TestAppContext};
    use indoc::indoc;
    use language::{Buffer, language_settings::BracketPairGuidesMode};
    use languages::rust_lang;
    use settings::BracketPairGuidesSettingsContent;

    use crate::{
        bracket_pair_guides::BracketPairGuidesState,
        editor_tests::{init_test, update_test_language_settings},
        test::editor_lsp_test_context::EditorLspTestContext,
    };

    fn enable_guides(
        cx: &mut TestAppContext,
        bracket_pairs: BracketPairGuidesMode,
        bracket_pairs_horizontal: BracketPairGuidesMode,
        highlight_active_bracket_pair: bool,
    ) {
        init_test(cx, |_| {});
        update_test_language_settings(cx, &|settings| {
            settings.defaults.bracket_pair_guides = Some(BracketPairGuidesSettingsContent {
                bracket_pairs: Some(bracket_pairs),
                bracket_pairs_horizontal: Some(bracket_pairs_horizontal),
                highlight_active_bracket_pair: Some(highlight_active_bracket_pair),
            });
        });
    }

    fn guides_markup(cx: &mut EditorLspTestContext) -> String {
        let snapshot = cx.update_editor(|editor, window, cx| editor.snapshot(window, cx));
        let guides = cx
            .update_editor(|editor, _, cx| editor.bracket_pair_guides(&snapshot, cx))
            .unwrap_or_default();
        guides
            .iter()
            .map(|guide| {
                let mut result = match guide.vertical_rows {
                    Some((start_row, end_row)) => format!(
                        "column={} rows={}..={} depth={}{}",
                        guide.column,
                        start_row.0,
                        end_row.0,
                        guide.depth,
                        if guide.active { " active" } else { "" },
                    ),
                    None => format!(
                        "column={} underline depth={}{}",
                        guide.column,
                        guide.depth,
                        if guide.active { " active" } else { "" },
                    ),
                };
                for horizontal in &guide.horizontal_guides {
                    result.push_str(&format!(
                        " h(row={}, {}, {}..{})",
                        horizontal.row.0,
                        if horizontal.at_top { "top" } else { "bottom" },
                        guide.column,
                        horizontal.end_column,
                    ));
                }
                result
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[gpui::test]
    async fn test_vertical_guides_for_nested_blocks(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::Disabled,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            ˇfn main() {
                if true {
                    foo();
                }
            }
        "});

        assert_eq!(
            guides_markup(&mut cx),
            indoc! {"
                column=0 rows=1..=3 depth=0
                column=4 rows=2..=2 depth=1
            "}
            .trim_end(),
            "Each multi-line block should have a vertical guide at the indentation of its content"
        );
    }

    #[gpui::test]
    async fn test_horizontal_guides_connect_brackets_to_vertical_guide(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::All,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            ˇfn main() {
                let x = foo(bar,
                    baz);
            }
        "});

        assert_eq!(
            guides_markup(&mut cx),
            indoc! {"
                column=0 rows=1..=2 depth=0 h(row=0, bottom, 0..10)
                column=8 rows=2..=2 depth=1 h(row=1, bottom, 8..15) h(row=2, bottom, 8..11)
            "}
            .trim_end(),
            "A bracket in the middle of a line should be connected to the vertical guide with a horizontal segment"
        );
    }

    #[gpui::test]
    async fn test_active_guides_only_render_the_innermost_pair(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::Active,
            BracketPairGuidesMode::Disabled,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            ˇfn main() {
                if true {
                    ˇfoo();
                }
            }
        "});

        assert_eq!(
            guides_markup(&mut cx),
            "column=4 rows=2..=2 depth=1 active",
            "Only the innermost pair containing the cursor should be rendered in active mode"
        );
    }

    #[gpui::test]
    async fn test_active_guides_prefer_the_innermost_pair_of_any_bracket_type(
        cx: &mut TestAppContext,
    ) {
        enable_guides(
            cx,
            BracketPairGuidesMode::Active,
            BracketPairGuidesMode::Disabled,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        // `[]` is nested inside `()` which is nested inside `{}`. With the cursor inside
        // `bar`, only the innermost pair (the square brackets) is shown and highlighted.
        cx.set_state(indoc! {"
            fn main() {
                let value = foo(
                    [
                        bar,ˇ
                    ]
                );
            }
        "});
        assert_eq!(
            guides_markup(&mut cx),
            "column=8 rows=2..=3 depth=2 active",
            "the innermost square bracket pair should win over the enclosing parentheses and braces"
        );

        // Right before `[`, the cursor still belongs to the parenthesized pair.
        cx.set_state(indoc! {"
            fn main() {
                let value = foo(
                    ˇ[
                        bar,
                    ]
                );
            }
        "});
        assert_eq!(
            guides_markup(&mut cx),
            "column=4 rows=2..=4 depth=1 active",
            "moving out of the square brackets should activate the parenthesized pair"
        );

        // Before the call, the cursor belongs to the braced pair only.
        cx.set_state(indoc! {"
            fn main() {
                ˇlet value = foo(
                    [
                        bar,
                    ]
                );
            }
        "});
        assert_eq!(
            guides_markup(&mut cx),
            "column=0 rows=1..=5 depth=0 active",
            "moving out of the parentheses should activate the braced pair"
        );
    }

    #[gpui::test]
    async fn test_active_guides_do_not_highlight_when_disabled(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::Disabled,
            false,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            ˇfn main() {
                if true {
                    foo(ˇ);
                }
            }
        "});

        assert_eq!(
            guides_markup(&mut cx),
            indoc! {"
                column=0 rows=1..=3 depth=0
                column=4 rows=2..=2 depth=1
            "}
            .trim_end(),
            "Disabling active highlighting should keep guides in the normal color"
        );
    }

    #[gpui::test]
    async fn test_opening_line_keeps_only_the_horizontal_connector(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::All,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            ˇimpl XimHandler {
                pub fn new() -> Self {
                    Self {
                        im_id: Default::default(),
                    }
                }
            }
        "});

        assert_eq!(
            guides_markup(&mut cx),
            indoc! {"
                column=0 rows=1..=5 depth=0 h(row=0, bottom, 0..16)
                column=4 rows=2..=4 depth=1 h(row=1, bottom, 4..25)
                column=8 rows=3..=3 depth=2 h(row=2, bottom, 8..13)
            "}
            .trim_end(),
            "The vertical guide must not be drawn on the opening line, where it would cross the line's code"
        );
    }

    #[gpui::test]
    async fn test_cursor_adjacent_to_multiline_brackets_activates_the_pair(
        cx: &mut TestAppContext,
    ) {
        enable_guides(
            cx,
            BracketPairGuidesMode::Active,
            BracketPairGuidesMode::Disabled,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        // The cursor right after the opening bracket is inside the pair.
        cx.set_state(indoc! {"
            fn main() {
                foo(ˇ
                bar);
            }
        "});
        assert_eq!(
            guides_markup(&mut cx),
            "column=4 rows=2..=2 depth=1 active",
            "A cursor adjacent to the opening bracket should activate its pair"
        );

        // So is the cursor right before the closing bracket.
        cx.set_state(indoc! {"
            fn main() {
                foo(
                ˇbar);
            }
        "});
        assert_eq!(
            guides_markup(&mut cx),
            "column=4 rows=2..=2 depth=1 active",
            "A cursor adjacent to the closing bracket should activate its pair"
        );
    }

    #[gpui::test]
    async fn test_single_line_pairs_are_underlined(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::All,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state("ˇfn main() { foo(bar); }");

        assert_eq!(
            guides_markup(&mut cx),
            indoc! {"
                column=11 underline depth=0 h(row=0, bottom, 11..22)
                column=16 underline depth=1 h(row=0, bottom, 16..19)
            "}
            .trim_end(),
            "Pairs closed on the line they were opened should be underlined between their brackets"
        );

        // Empty pairs have no content to underline.
        cx.set_state("ˇfn main() {}");
        assert_eq!(
            guides_markup(&mut cx),
            "",
            "Pairs without content should not get an underline"
        );
    }

    #[gpui::test]
    async fn test_active_single_line_pair_gets_an_active_underline(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::Active,
            BracketPairGuidesMode::Active,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state("fn main() { foo(barˇ); }");

        assert_eq!(
            guides_markup(&mut cx),
            indoc! {"
                column=16 underline depth=1 active h(row=0, bottom, 16..19)
            "}
            .trim_end(),
            "With active-only guides, the innermost (same-line) pair should be the active one"
        );
    }

    #[gpui::test]
    async fn test_guides_are_disabled_by_default(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            ˇfn main() {
                if true {
                    foo();
                }
            }
        "});

        assert_eq!(
            guides_markup(&mut cx),
            "",
            "bracket pair guides should be disabled by default"
        );
    }

    #[gpui::test]
    async fn test_guides_are_disabled(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::Disabled,
            BracketPairGuidesMode::All,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            ˇfn main() {
                foo();
            }
        "});

        assert_eq!(
            guides_markup(&mut cx),
            "",
            "Disabling vertical guides should disable bracket pair guides entirely"
        );
    }

    #[gpui::test]
    async fn test_guides_for_pair_without_content_lines(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::Disabled,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            ˇfn main() {
            }
        "});

        assert_eq!(
            guides_markup(&mut cx),
            "column=0 rows=0..=0 depth=0",
            "An empty block should still have a vertical guide"
        );
    }

    #[gpui::test]
    async fn test_brackets_in_comments_and_strings_are_ignored(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::Disabled,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {r#"
            ˇfn main() {
                // }
                let s = "}";
            }
        "#});

        assert_eq!(
            guides_markup(&mut cx),
            "column=0 rows=1..=2 depth=0",
            "Brackets in comments and strings should not produce guides"
        );
    }

    #[gpui::test]
    async fn test_guides_in_large_block(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::Disabled,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        let body = (0..200)
            .map(|i| format!("    let value_{i} = {i};\n"))
            .collect::<String>();
        cx.set_state(&format!("ˇfn main() {{\n{body}}}"));

        assert_eq!(
            guides_markup(&mut cx),
            "column=0 rows=1..=200 depth=0",
            "A block spanning hundreds of rows should produce a single guide"
        );
    }

    #[gpui::test]
    async fn test_unmatched_brackets_produce_no_guides(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::Disabled,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            ˇfn main() {
                foo(
            }
        "});

        assert_eq!(
            guides_markup(&mut cx),
            "column=0 rows=1..=1 depth=0",
            "Unclosed brackets should not produce guides nor change the column of other pairs"
        );
    }

    #[gpui::test]
    async fn test_guides_update_after_edit(cx: &mut TestAppContext) {
        enable_guides(
            cx,
            BracketPairGuidesMode::All,
            BracketPairGuidesMode::Disabled,
            true,
        );
        let mut cx = EditorLspTestContext::new(
            Arc::into_inner(rust_lang()).unwrap(),
            Default::default(),
            cx,
        )
        .await;

        cx.set_state(indoc! {"
            fn main() {ˇ
                foo();
            }
        "});
        assert_eq!(guides_markup(&mut cx), "column=0 rows=1..=1 depth=0 active");

        cx.update_editor(|editor, window, cx| {
            editor.handle_input("\n", window, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.executor().run_until_parked();

        assert_eq!(
            guides_markup(&mut cx),
            "column=0 rows=1..=2 depth=0 active",
            "Editing should move guides in the same frame"
        );
    }

    #[gpui::test]
    fn test_bracket_pair_guide_indentation_memoization_at_scale(cx: &mut TestAppContext) {
        let body = "    statement;\n".repeat(20_000);
        let text = format!("fn main() {{\n{body}}}\n");
        let buffer = cx.new(|cx| Buffer::local(text.clone(), cx).with_language(rust_lang(), cx));

        let snapshot = cx.update(|cx| buffer.read(cx).snapshot());
        let buffer_id = snapshot.remote_id();
        let open_offset = text.find('{').expect("opening bracket");
        let close_offset = text.rfind('}').expect("closing bracket");
        let open_row = 0;
        // Exclude the line holding the closing bracket so that the enclosing content
        // determines the minimum indentation.
        let close_row = snapshot.max_point().row - 2;

        let mut state = BracketPairGuidesState::default();
        state.update_version(buffer_id, snapshot.version().clone());

        let started = std::time::Instant::now();
        let min_indentation =
            state.min_indentation(&snapshot, open_offset, close_offset, open_row, close_row, 4);
        let first_scan = started.elapsed();
        assert_eq!(
            min_indentation, 4,
            "the minimum indentation of a 20k line block should consider every content line"
        );

        // A second call for the same pair must be served from the memoized value.
        let started = std::time::Instant::now();
        assert_eq!(
            state.min_indentation(&snapshot, open_offset, close_offset, open_row, close_row, 4,),
            4
        );
        println!(
            "first scan {first_scan:?}, memoized scan {:?}",
            started.elapsed()
        );

        // Editing the buffer must invalidate the memoized value.
        cx.update(|cx| {
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(open_offset + 17..open_offset + 21, "")], None, cx);
            });
        });
        let snapshot = cx.update(|cx| buffer.read(cx).snapshot());
        let close_offset = snapshot
            .text()
            .rfind('}')
            .expect("closing bracket after edit");
        state.update_version(buffer_id, snapshot.version().clone());
        assert_eq!(
            state.min_indentation(
                &snapshot,
                open_offset,
                close_offset,
                open_row,
                snapshot.max_point().row - 2,
                4,
            ),
            0,
            "after removing the indentation of the first content line, the cached value must be refreshed"
        );
    }
}
