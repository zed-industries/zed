use editor::movement;
use gpui::{Action, Context, Window};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    Vim,
    state::{Mode, Register},
};

/// Pastes text from the specified register at the cursor position.
#[derive(Clone, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = vim)]
#[serde(deny_unknown_fields)]
pub struct HelixPaste {
    #[serde(default)]
    before: bool,
    #[serde(default)]
    clipboard: bool,
}

pub(super) fn replacement_texts(register: Register, selection_count: usize) -> Vec<String> {
    let text = register.text;
    let clipboard_selections = register.clipboard_selections;
    let mut replacement_texts: Vec<String> = Vec::with_capacity(selection_count);
    let mut start_offset = 0;

    for index in 0..selection_count {
        let to_insert = if let Some(clipboard_selection) = clipboard_selections
            .as_ref()
            .and_then(|selections| selections.get(index))
        {
            let end_offset = start_offset + clipboard_selection.len;
            let text = text[start_offset..end_offset].to_string();
            start_offset = if clipboard_selection.is_entire_line {
                end_offset
            } else {
                end_offset + 1
            };
            text
        } else if let Some(last_text) = replacement_texts.last() {
            last_text.to_owned()
        } else {
            text.to_string()
        };
        replacement_texts.push(to_insert);
    }

    replacement_texts
}

impl Vim {
    pub fn helix_paste(
        &mut self,
        action: &HelixPaste,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.record_current_action(cx);
        self.store_visual_marks(window, cx);
        let count = Vim::take_count(cx).unwrap_or(1);
        // TODO: vim paste calls take_forced_motion here, but I don't know what that does
        // (none of the other helix_ methods call it)

        self.update_editor(cx, |vim, editor, cx| {
            if editor.read_only(cx) {
                return;
            }

            editor.transact(window, cx, |editor, window, cx| {
                editor.set_clip_at_line_ends(false, cx);

                let selected_register = vim.selected_register.take();
                let target_register = if action.clipboard {
                    Some('+')
                } else {
                    selected_register
                };

                let Some(register) = Vim::update_globals(cx, |globals, cx| {
                    globals.read_register(target_register, Some(editor), cx)
                })
                .filter(|reg| !reg.text.is_empty()) else {
                    return;
                };

                let display_map = editor.display_snapshot(cx);
                let current_selections = editor.selections.all_adjusted_display(&display_map);

                // The clipboard can have multiple selections, and there can
                // be multiple selections. Helix zips them together, so the first
                // clipboard entry gets pasted at the first selection, the second
                // entry gets pasted at the second selection, and so on. If there
                // are more clipboard selections than selections, the extra ones
                // don't get pasted anywhere. If there are more selections than
                // clipboard selections, the last clipboard selection gets
                // pasted at all remaining selections.

                let mut edits = Vec::new();
                let mut new_selections = Vec::new();
                let replacement_texts = replacement_texts(register, current_selections.len());

                let line_mode = replacement_texts.iter().any(|text| text.ends_with('\n'));

                for (to_insert, sel) in replacement_texts.into_iter().zip(current_selections) {
                    // Helix doesn't care about the head/tail of the selection.
                    // Pasting before means pasting before the whole selection.
                    let display_point = if line_mode {
                        if action.before {
                            movement::line_beginning(&display_map, sel.start)
                        } else {
                            if sel.start == sel.end {
                                movement::right(
                                    &display_map,
                                    movement::line_end(&display_map, sel.end, false),
                                )
                            } else {
                                sel.end
                            }
                        }
                    } else if action.before {
                        sel.start
                    } else if sel.start == sel.end {
                        // In Helix, a single-point cursor is "on top" of a
                        // character, and pasting after means after that character.
                        // At line end this means the next line. But on an empty
                        // line there is no character, so paste at the cursor.
                        let right = movement::right(&display_map, sel.end);
                        if right.row() != sel.end.row() && sel.end.column() == 0 {
                            sel.end
                        } else {
                            right
                        }
                    } else {
                        sel.end
                    };
                    let point = display_point.to_point(&display_map);
                    let snapshot = display_map.buffer_snapshot();
                    new_selections
                        .push(snapshot.anchor_before(point)..snapshot.anchor_after(point));
                    edits.push((point..point, to_insert.repeat(count)));
                }

                editor.edit(edits, cx);

                editor.change_selections(Default::default(), window, cx, |s| {
                    s.select_ranges(new_selections);
                })
            });
        });

        self.switch_mode(Mode::HelixNormal, true, window, cx);
    }
}

#[cfg(test)]
mod test {
    use indoc::indoc;

    use gpui::ClipboardItem;
    use settings::UseSystemClipboard;

    use crate::{state::Mode, test::VimTestContext};

    #[gpui::test]
    async fn test_helix_paste_honors_system_clipboard_by_default(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.enable_helix();
        cx.set_state(
            indoc! {"
            The quiˇck brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        cx.write_to_clipboard(ClipboardItem::new_string("clipboard".to_string()));
        cx.simulate_keystrokes("p");
        cx.assert_state(
            indoc! {"
            The quic«clipboardˇ»k brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );
    }

    #[gpui::test]
    async fn test_helix_paste_ignores_system_clipboard_when_disabled(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_use_system_clipboard(UseSystemClipboard::Never);
        cx.enable_helix();
        cx.set_state(
            indoc! {"
            The quiˇck brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        cx.write_to_clipboard(ClipboardItem::new_string("clipboard".to_string()));
        cx.simulate_keystrokes("p");
        cx.assert_state(
            indoc! {"
            The quiˇck brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );
    }

    #[gpui::test]
    async fn test_system_clipboard_crlf_paste_at_end_of_buffer(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.enable_helix();
        cx.set_state("ˇ", Mode::HelixNormal);

        cx.write_to_clipboard(ClipboardItem::new_string("a\r\nb".to_string()));
        cx.simulate_keystrokes("\" + p");

        cx.assert_state("«a\nbˇ»", Mode::HelixNormal);
    }

    #[gpui::test]
    async fn test_paste_in_expanded_deleted_hunk(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.enable_helix();
        cx.set_state("ˇkept\n", Mode::HelixNormal);
        cx.set_head_text("kept\ndeleted\n");
        cx.update_editor(|editor, window, cx| {
            editor.expand_all_diff_hunks(&editor::actions::ExpandAllDiffHunks, window, cx);
        });

        cx.write_to_clipboard(ClipboardItem::new_string("replacement text".to_string()));
        cx.simulate_keystrokes("j p");

        let buffer_text = cx.update_editor(|editor, _window, cx| {
            let buffer = editor
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("test editor should contain one buffer");
            buffer.read(cx).snapshot().text()
        });
        assert_eq!(buffer_text, "kept\n");
    }

    #[gpui::test]
    async fn test_read_only_paste(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.enable_helix();
        cx.set_state("aˇb", Mode::HelixNormal);
        cx.write_to_clipboard(ClipboardItem::new_string("clipboard".to_string()));
        cx.update_editor(|editor, _window, _cx| editor.set_read_only(true));

        cx.simulate_keystrokes("p");

        cx.assert_state("aˇb", Mode::HelixNormal);
    }

    #[gpui::test]
    async fn test_paste(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.enable_helix();
        cx.set_state(
            indoc! {"
            The «quiˇ»ck brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        cx.simulate_keystrokes("y w p");

        cx.assert_state(
            indoc! {"
            The quick «quiˇ»brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        // Pasting before the selection:
        cx.set_state(
            indoc! {"
            The quick brown
            fox «jumpsˇ» over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("shift-p");
        cx.assert_state(
            indoc! {"
            The quick brown
            fox «quiˇ»jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );
    }

    #[gpui::test]
    async fn test_point_selection_paste(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.enable_helix();
        cx.set_state(
            indoc! {"
            The quiˇck brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        cx.simulate_keystrokes("y");

        // Pasting before the selection:
        cx.set_state(
            indoc! {"
            The quick brown
            fox jumpsˇ over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("shift-p");
        cx.assert_state(
            indoc! {"
            The quick brown
            fox jumps«cˇ» over
            the lazy dog."},
            Mode::HelixNormal,
        );

        // Pasting after the selection:
        cx.set_state(
            indoc! {"
            The quick brown
            fox jumpsˇ over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("p");
        cx.assert_state(
            indoc! {"
            The quick brown
            fox jumps «cˇ»over
            the lazy dog."},
            Mode::HelixNormal,
        );

        // Pasting after the selection at the end of a line:
        cx.set_state(
            indoc! {"
            The quick brown
            fox jumps overˇ
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("p");
        cx.assert_state(
            indoc! {"
            The quick brown
            fox jumps over
            «cˇ»the lazy dog."},
            Mode::HelixNormal,
        );
    }

    #[gpui::test]
    async fn test_multi_cursor_paste(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.enable_helix();
        // Select two blocks of text.
        cx.set_state(
            indoc! {"
            The «quiˇ»ck brown
            fox ju«mpsˇ» over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("y");

        // Only one cursor: only the first block gets pasted.
        cx.set_state(
            indoc! {"
            ˇThe quick brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("shift-p");
        cx.assert_state(
            indoc! {"
            «quiˇ»The quick brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        // Two cursors: both get pasted.
        cx.set_state(
            indoc! {"
            ˇThe ˇquick brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("shift-p");
        cx.assert_state(
            indoc! {"
            «quiˇ»The «mpsˇ»quick brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        // Three cursors: the second yanked block is duplicated.
        cx.set_state(
            indoc! {"
            ˇThe ˇquick brown
            fox jumpsˇ over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("shift-p");
        cx.assert_state(
            indoc! {"
            «quiˇ»The «mpsˇ»quick brown
            fox jumps«mpsˇ» over
            the lazy dog."},
            Mode::HelixNormal,
        );

        // Again with three cursors. All three should be pasted twice.
        cx.set_state(
            indoc! {"
            ˇThe ˇquick brown
            fox jumpsˇ over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("2 shift-p");
        cx.assert_state(
            indoc! {"
            «quiquiˇ»The «mpsmpsˇ»quick brown
            fox jumps«mpsmpsˇ» over
            the lazy dog."},
            Mode::HelixNormal,
        );
    }

    #[gpui::test]
    async fn test_line_mode_paste(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.enable_helix();
        cx.set_state(
            indoc! {"
            The quick brow«n
            ˇ»fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        cx.simulate_keystrokes("y shift-p");

        cx.assert_state(
            indoc! {"
            «n
            ˇ»The quick brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        // In line mode, if we're in the middle of a line then pasting before pastes on
        // the line before.
        cx.set_state(
            indoc! {"
            The quick brown
            fox jumpsˇ over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("shift-p");
        cx.assert_state(
            indoc! {"
            The quick brown
            «n
            ˇ»fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        // In line mode, if we're in the middle of a line then pasting after pastes on
        // the line after.
        cx.set_state(
            indoc! {"
            The quick brown
            fox jumpsˇ over
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("p");
        cx.assert_state(
            indoc! {"
            The quick brown
            fox jumps over
            «n
            ˇ»the lazy dog."},
            Mode::HelixNormal,
        );

        // If we're currently at the end of a line, "the line after"
        // means right after the cursor.
        cx.set_state(
            indoc! {"
            The quick brown
            fox jumps overˇ
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("p");
        cx.assert_state(
            indoc! {"
            The quick brown
            fox jumps over
            «n
            ˇ»the lazy dog."},
            Mode::HelixNormal,
        );

        cx.set_state(
            indoc! {"

            The quick brown
            fox jumps overˇ
            the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("x y up up p");
        cx.assert_state(
            indoc! {"

            «fox jumps over
            ˇ»The quick brown
            fox jumps over
            the lazy dog."},
            Mode::HelixNormal,
        );

        cx.set_state(
            indoc! {"
            «The quick brown
            fox jumps over
            ˇ»the lazy dog."},
            Mode::HelixNormal,
        );
        cx.simulate_keystrokes("y p p");
        cx.assert_state(
            indoc! {"
            The quick brown
            fox jumps over
            The quick brown
            fox jumps over
            «The quick brown
            fox jumps over
            ˇ»the lazy dog."},
            Mode::HelixNormal,
        );
    }

    #[gpui::test]
    async fn test_space_clipboard_paste(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.enable_helix();

        cx.write_to_clipboard(ClipboardItem::new_string("CLIP".to_string()));

        // `space p` pastes from system clipboard after the character under the cursor.
        cx.set_state("The quiˇck brown", Mode::HelixNormal);
        cx.simulate_keystrokes("space p");
        cx.assert_state("The quic«CLIPˇ»k brown", Mode::HelixNormal);

        // `space shift-p` pastes from system clipboard before the character under the cursor.
        cx.set_state("The quiˇck brown", Mode::HelixNormal);
        cx.simulate_keystrokes("space shift-p");
        cx.assert_state("The qui«CLIPˇ»ck brown", Mode::HelixNormal);

        // Works in select mode and returns to normal mode.
        cx.set_state("The «quickˇ» brown", Mode::HelixSelect);
        cx.simulate_keystrokes("space shift-p");
        cx.assert_state("The «CLIPˇ»quick brown", Mode::HelixNormal);

        cx.set_state("The «quickˇ» brown", Mode::HelixSelect);
        cx.simulate_keystrokes("space p");
        cx.assert_state("The quick«CLIPˇ» brown", Mode::HelixNormal);

        // Always uses the system clipboard even when `use_system_clipboard` is `never`.
        cx.set_use_system_clipboard(UseSystemClipboard::Never);

        cx.set_state("«localˇ» text", Mode::HelixNormal);
        cx.simulate_keystrokes("y");
        cx.write_to_clipboard(ClipboardItem::new_string("SYS".to_string()));

        cx.set_state("aˇbc", Mode::HelixNormal);
        cx.simulate_keystrokes("p");
        cx.assert_state("ab«localˇ»c", Mode::HelixNormal);

        cx.set_state("aˇbc", Mode::HelixNormal);
        cx.simulate_keystrokes("space p");
        cx.assert_state("ab«SYSˇ»c", Mode::HelixNormal);

        cx.set_state("aˇbc", Mode::HelixNormal);
        cx.simulate_keystrokes("space shift-p");
        cx.assert_state("a«SYSˇ»bc", Mode::HelixNormal);

        // Unbinding `space` in Helix mode does not break `] space` / `[ space`.
        cx.set_state("aˇbc", Mode::HelixNormal);
        cx.simulate_keystrokes("] space");
        cx.assert_state("aˇbc\n", Mode::HelixNormal);

        cx.set_state("aˇbc", Mode::HelixNormal);
        cx.simulate_keystrokes("[ space");
        cx.assert_state("\naˇbc", Mode::HelixNormal);
    }
}
