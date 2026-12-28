use editor::{Editor, EditorSettings, MultiBufferOffset, SelectionEffects};
use gpui::{Action, Context, TaskExt, Window, actions};
use language::{CharKind, Point};
use schemars::JsonSchema;
use search::{BufferSearchBar, SearchOptions, buffer_search};
use serde::Deserialize;
use settings::Settings;
use std::{iter::Peekable, str::Chars};
use util::serde::default_true;
use workspace::{notifications::NotifyResultExt, searchable::Direction};

use crate::{
    Vim, VimSettings,
    command::CommandRange,
    motion::Motion,
    state::{Mode, SearchState},
};

/// Moves to the next search match.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = vim)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveToNext {
    #[serde(default = "default_true")]
    case_sensitive: bool,
    #[serde(default)]
    partial_word: bool,
    #[serde(default = "default_true")]
    regex: bool,
}

/// Moves to the previous search match.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = vim)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveToPrevious {
    #[serde(default = "default_true")]
    case_sensitive: bool,
    #[serde(default)]
    partial_word: bool,
    #[serde(default = "default_true")]
    regex: bool,
}

/// Searches for the word under the cursor without moving.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = vim)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchUnderCursor {
    #[serde(default = "default_true")]
    case_sensitive: bool,
    #[serde(default)]
    partial_word: bool,
    #[serde(default = "default_true")]
    regex: bool,
}

/// Searches for the word under the cursor without moving (backwards).
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = vim)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchUnderCursorPrevious {
    #[serde(default = "default_true")]
    case_sensitive: bool,
    #[serde(default)]
    partial_word: bool,
    #[serde(default = "default_true")]
    regex: bool,
}

/// Initiates a search operation with the specified parameters.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = vim)]
#[serde(deny_unknown_fields)]
pub(crate) struct Search {
    #[serde(default)]
    backwards: bool,
    #[serde(default = "default_true")]
    regex: bool,
}

/// Executes a find command to search for patterns in the buffer.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = vim)]
#[serde(deny_unknown_fields)]
pub struct FindCommand {
    pub query: String,
    pub backwards: bool,
}

/// Executes a search and replace command within the specified range.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = vim, no_json, no_register)]
pub struct ReplaceCommand {
    pub(crate) range: CommandRange,
    pub(crate) replacement: Replacement,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Replacement {
    search: String,
    replacement: String,
    case_sensitive: Option<bool>,
    flag_n: bool,
    flag_g: bool,
    flag_c: bool,
}

actions!(
    vim,
    [
        /// Submits the current search query.
        SearchSubmit,
        /// Moves to the next search match.
        MoveToNextMatch,
        /// Moves to the previous search match.
        MoveToPreviousMatch
    ]
);

pub(crate) fn register(editor: &mut Editor, cx: &mut Context<Vim>) {
    Vim::action(editor, cx, Vim::move_to_next);
    Vim::action(editor, cx, Vim::move_to_previous);
    Vim::action(editor, cx, Vim::search_under_cursor);
    Vim::action(editor, cx, Vim::search_under_cursor_previous);
    Vim::action(editor, cx, Vim::move_to_next_match);
    Vim::action(editor, cx, Vim::move_to_previous_match);
    Vim::action(editor, cx, Vim::search);
    Vim::action(editor, cx, Vim::search_deploy);
    Vim::action(editor, cx, Vim::find_command);
    Vim::action(editor, cx, Vim::replace_command);
}

impl Vim {
    fn search_under_cursor(
        &mut self,
        action: &SearchUnderCursor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_internal(
            Direction::Next,
            action.case_sensitive,
            !action.partial_word,
            action.regex,
            false,
            window,
            cx,
        )
    }

    fn search_under_cursor_previous(
        &mut self,
        action: &SearchUnderCursorPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_internal(
            Direction::Prev,
            action.case_sensitive,
            !action.partial_word,
            action.regex,
            false,
            window,
            cx,
        )
    }

    fn move_to_next(&mut self, action: &MoveToNext, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to_internal(
            Direction::Next,
            action.case_sensitive,
            !action.partial_word,
            action.regex,
            true,
            window,
            cx,
        )
    }

    fn move_to_previous(
        &mut self,
        action: &MoveToPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_internal(
            Direction::Prev,
            action.case_sensitive,
            !action.partial_word,
            action.regex,
            true,
            window,
            cx,
        )
    }

    fn move_to_next_match(
        &mut self,
        _: &MoveToNextMatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_match_internal(self.search.direction, window, cx)
    }

    fn move_to_previous_match(
        &mut self,
        _: &MoveToPreviousMatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_match_internal(self.search.direction.opposite(), window, cx)
    }

    fn search(&mut self, action: &Search, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.pane(window, cx) else {
            return;
        };
        let direction = if action.backwards {
            Direction::Prev
        } else {
            Direction::Next
        };
        let count = Vim::take_count(cx).unwrap_or(1);
        Vim::take_forced_motion(cx);
        let prior_selections = self.editor_selections(window, cx);

        let Some(search_bar) = pane
            .read(cx)
            .toolbar()
            .read(cx)
            .item_of_type::<BufferSearchBar>()
        else {
            return;
        };

        let shown = search_bar.update(cx, |search_bar, cx| {
            if !search_bar.show(window, cx) {
                return false;
            }

            search_bar.select_query(window, cx);
            cx.focus_self(window);

            search_bar.set_replacement(None, cx);
            let mut options = SearchOptions::NONE;
            if action.regex && VimSettings::get_global(cx).use_regex_search {
                options |= SearchOptions::REGEX;
            }
            if action.backwards {
                options |= SearchOptions::BACKWARDS;
            }
            if EditorSettings::get_global(cx).search.case_sensitive {
                options |= SearchOptions::CASE_SENSITIVE;
            }
            search_bar.set_search_options(options, cx);
            true
        });

        if !shown {
            return;
        }

        let subscription = cx.subscribe_in(&search_bar, window, |vim, _, event, window, cx| {
            if let buffer_search::Event::Dismissed = event {
                if !vim.search.prior_selections.is_empty() {
                    let prior_selections = std::mem::take(&mut vim.search.prior_selections);
                    vim.update_editor(cx, |_, editor, cx| {
                        editor.change_selections(Default::default(), window, cx, |s| {
                            s.select_ranges(prior_selections);
                        });
                    });
                }
            }
        });

        let prior_mode = if self.temp_mode {
            Mode::Insert
        } else {
            self.mode
        };

        self.search = SearchState {
            direction,
            count,
            cmd_f_search: false,
            prior_selections,
            prior_operator: self.operator_stack.last().cloned(),
            prior_mode,
            helix_select: false,
            _dismiss_subscription: Some(subscription),
        }
    }

    // hook into the existing to clear out any vim search state on cmd+f or edit -> find.
    fn search_deploy(&mut self, _: &buffer_search::Deploy, _: &mut Window, cx: &mut Context<Self>) {
        // Preserve the current mode when resetting search state
        let current_mode = self.mode;
        self.search = Default::default();
        self.search.prior_mode = current_mode;
        self.search.cmd_f_search = true;
        cx.propagate();
    }

    pub fn search_submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store_visual_marks(window, cx);
        let Some(pane) = self.pane(window, cx) else {
            return;
        };
        let new_selections = self.editor_selections(window, cx);
        let result = pane.update(cx, |pane, cx| {
            let search_bar = pane.toolbar().read(cx).item_of_type::<BufferSearchBar>()?;
            if self.search.helix_select {
                search_bar.update(cx, |search_bar, cx| {
                    search_bar.select_all_matches(&Default::default(), window, cx)
                });
                return None;
            }
            search_bar.update(cx, |search_bar, cx| {
                let mut count = self.search.count;
                let direction = self.search.direction;
                search_bar.has_active_match();
                let new_head = new_selections.last()?.start;
                let is_different_head = self
                    .search
                    .prior_selections
                    .last()
                    .is_none_or(|range| range.start != new_head);

                if is_different_head {
                    count = count.saturating_sub(1)
                }
                self.search.count = 1;
                search_bar.select_match(direction, count, window, cx);
                search_bar.focus_editor(&Default::default(), window, cx);

                let prior_selections = std::mem::take(&mut self.search.prior_selections);
                let prior_mode = self.search.prior_mode;
                let prior_operator = self.search.prior_operator.take();

                let query = search_bar.query(cx).into();
                Vim::globals(cx).registers.insert('/', query);
                Some((prior_selections, prior_mode, prior_operator))
            })
        });

        let Some((mut prior_selections, prior_mode, prior_operator)) = result else {
            return;
        };

        let new_selections = self.editor_selections(window, cx);

        // If the active editor has changed during a search, don't panic.
        if prior_selections.iter().any(|s| {
            self.update_editor(cx, |_, editor, cx| {
                !s.start
                    .is_valid(&editor.snapshot(window, cx).buffer_snapshot())
            })
            .unwrap_or(true)
        }) {
            prior_selections.clear();
        }

        if prior_mode != self.mode {
            self.switch_mode(prior_mode, true, window, cx);
        }
        if let Some(operator) = prior_operator {
            self.push_operator(operator, window, cx);
        };
        self.search_motion(
            Motion::ZedSearchResult {
                prior_selections,
                new_selections,
            },
            window,
            cx,
        );
    }

    pub fn move_to_match_internal(
        &mut self,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.pane(window, cx) else {
            return;
        };
        let count = Vim::take_count(cx).unwrap_or(1);
        Vim::take_forced_motion(cx);

        if self.search.cmd_f_search {
            self.search.cmd_f_search = false;
            if self.mode.is_visual() {
                self.switch_mode(Mode::Normal, false, window, cx);
            }
            self.sync_vim_settings(window, cx);
        }

        let prior_selections = self.editor_selections(window, cx);

        let success = pane.update(cx, |pane, cx| {
            let Some(search_bar) = pane.toolbar().read(cx).item_of_type::<BufferSearchBar>() else {
                return false;
            };
            search_bar.update(cx, |search_bar, cx| {
                if !search_bar.has_active_match() || !search_bar.show(window, cx) {
                    return false;
                }
                search_bar.select_match(direction, count, window, cx);
                true
            })
        });
        if !success {
            return;
        }

        let new_selections = self.editor_selections(window, cx);
        self.search_motion(
            Motion::ZedSearchResult {
                prior_selections,
                new_selections,
            },
            window,
            cx,
        );
    }

    pub fn move_to_internal(
        &mut self,
        direction: Direction,
        case_sensitive: bool,
        whole_word: bool,
        regex: bool,
        move_cursor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.pane(window, cx) else {
            return;
        };
        let count = Vim::take_count(cx).unwrap_or(1);
        Vim::take_forced_motion(cx);

        if self.search.cmd_f_search {
            self.search.cmd_f_search = false;
            if self.mode.is_visual() {
                self.switch_mode(Mode::Normal, false, window, cx);
            }
            self.sync_vim_settings(window, cx);
        }

        let prior_selections = self.editor_selections(window, cx);
        let vim = cx.entity();

        let query = self
            .update_editor(cx, |_, editor, cx| -> Option<String> {
                let display_snapshot = editor.display_snapshot(cx);
                let buffer_snapshot = display_snapshot.buffer();
                let selection = editor
                    .selections
                    .newest::<MultiBufferOffset>(&display_snapshot);

                // A selection, such as a visual one, is used as the query
                // as is.
                // Returning `None` leaves that to the search bar's
                // `query_suggestion` further down.
                if !selection.is_empty() {
                    return None;
                }

                // Like vim, search for the first word at or after the cursor
                // on its line, falling back to the first run of punctuation
                // when no word follows. The scan only locates the first
                // character of that run, `surrounding_word` then expands it
                // in both directions.
                //
                // The offsets stored are the ones right after the character
                // rather than before it because, at a boundary,
                // `surrounding_word` picks the higher kind of its two
                // neighbors, so from the start of `(` in `function_call(` it
                // would return `function_call` instead of `(`.
                let mut punctuation_offset = None;
                let mut word_offset = None;
                let classifier = buffer_snapshot.char_classifier_at(selection.start);

                for (ch, offset) in display_snapshot
                    .buffer_chars_at(selection.start)
                    .take_while(|(ch, _)| *ch != '\n')
                {
                    match classifier.kind(ch) {
                        // A word always wins over punctuation, so the scan
                        // can stop at the first one. Punctuation can't stop
                        // it, since a word may still follow.
                        CharKind::Word => {
                            word_offset = Some(offset + ch.len_utf8());
                            break;
                        }
                        CharKind::Punctuation => {
                            punctuation_offset.get_or_insert(offset + ch.len_utf8());
                        }
                        CharKind::Whitespace => {}
                    }
                }

                let (range, _) =
                    buffer_snapshot.surrounding_word(word_offset.or(punctuation_offset)?, None);

                // When the run starts to the right of the cursor, vim jumps
                // past that occurrence instead of to it.
                // As such, we move the cursor onto it first as that makes the
                // search treat it as the current match and we avoid scrolling
                // as the search will deal with that already.
                if move_cursor && range.start > selection.start {
                    editor.change_selections(
                        SelectionEffects::no_scroll(),
                        window,
                        cx,
                        |selections| {
                            selections.select_ranges([range.start..range.start]);
                        },
                    );
                }

                Some(buffer_snapshot.text_for_range(range).collect())
            })
            .flatten();

        let searched = pane.update(cx, |pane, cx| {
            self.search.direction = direction;
            let Some(search_bar) = pane.toolbar().read(cx).item_of_type::<BufferSearchBar>() else {
                return false;
            };
            let search = search_bar.update(cx, |search_bar, cx| {
                let mut options = SearchOptions::NONE;
                if case_sensitive {
                    options |= SearchOptions::CASE_SENSITIVE;
                }
                if regex {
                    options |= SearchOptions::REGEX;
                }
                if whole_word {
                    options |= SearchOptions::WHOLE_WORD;
                }
                if !search_bar.show(window, cx) {
                    return None;
                }
                let Some(query) = query.or_else(|| {
                    search_bar.query_suggestion(
                        Some(settings::SeedQuerySetting::Selection),
                        window,
                        cx,
                    )
                }) else {
                    drop(search_bar.search("", None, false, window, cx));
                    return None;
                };

                let query = regex::escape(&query);
                Some(search_bar.search(&query, Some(options), true, window, cx))
            });

            let Some(search) = search else { return false };

            if move_cursor {
                let search_bar = search_bar.downgrade();
                cx.spawn_in(window, async move |_, cx| {
                    search.await?;
                    search_bar.update_in(cx, |search_bar, window, cx| {
                        search_bar.select_match(direction, count, window, cx);

                        vim.update(cx, |vim, cx| {
                            let new_selections = vim.editor_selections(window, cx);
                            vim.search_motion(
                                Motion::ZedSearchResult {
                                    prior_selections,
                                    new_selections,
                                },
                                window,
                                cx,
                            )
                        });
                    })?;
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
            }
            true
        });
        if !searched {
            self.clear_operator(window, cx)
        }

        if self.mode.is_visual() {
            self.switch_mode(Mode::Normal, false, window, cx)
        }
    }

    fn find_command(&mut self, action: &FindCommand, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.pane(window, cx) else {
            return;
        };
        pane.update(cx, |pane, cx| {
            if let Some(search_bar) = pane.toolbar().read(cx).item_of_type::<BufferSearchBar>() {
                let search = search_bar.update(cx, |search_bar, cx| {
                    if !search_bar.show(window, cx) {
                        return None;
                    }
                    let mut query = action.query.clone();
                    if query.is_empty() {
                        query = search_bar.query(cx);
                    };

                    let mut options = SearchOptions::REGEX | SearchOptions::CASE_SENSITIVE;
                    if search_bar.should_use_smartcase_search(cx) {
                        options.set(
                            SearchOptions::CASE_SENSITIVE,
                            search_bar.is_contains_uppercase(&query),
                        );
                    }

                    Some(search_bar.search(&query, Some(options), true, window, cx))
                });
                let Some(search) = search else { return };
                let search_bar = search_bar.downgrade();
                let direction = if action.backwards {
                    Direction::Prev
                } else {
                    Direction::Next
                };
                cx.spawn_in(window, async move |_, cx| {
                    search.await?;
                    search_bar.update_in(cx, |search_bar, window, cx| {
                        search_bar.select_match(direction, 1, window, cx)
                    })?;
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
            }
        })
    }

    fn replace_command(
        &mut self,
        action: &ReplaceCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let replacement = action.replacement.clone();
        let Some(((pane, workspace), editor)) = self
            .pane(window, cx)
            .zip(self.workspace(window, cx))
            .zip(self.editor())
        else {
            return;
        };
        if let Some(result) = self.update_editor(cx, |vim, editor, cx| {
            let range = action.range.buffer_range(vim, editor, window, cx)?;
            let snapshot = editor.snapshot(window, cx);
            let snapshot = snapshot.buffer_snapshot();
            let end_point = Point::new(range.end.0, snapshot.line_len(range.end));
            let range = snapshot.anchor_before(Point::new(range.start.0, 0))
                ..snapshot.anchor_after(end_point);
            editor.set_search_within_ranges(&[range], cx);
            anyhow::Ok(())
        }) {
            workspace.update(cx, |workspace, cx| {
                result.notify_err(workspace, cx);
            })
        }
        let Some(search_bar) = pane.update(cx, |pane, cx| {
            pane.toolbar().read(cx).item_of_type::<BufferSearchBar>()
        }) else {
            return;
        };
        let mut options = SearchOptions::REGEX;
        let search = search_bar.update(cx, |search_bar, cx| {
            if !search_bar.show(window, cx) {
                return None;
            }

            let search = if replacement.search.is_empty() {
                search_bar.query(cx)
            } else {
                replacement.search
            };

            if let Some(case) = replacement.case_sensitive {
                options.set(SearchOptions::CASE_SENSITIVE, case)
            } else if search_bar.should_use_smartcase_search(cx) {
                options.set(
                    SearchOptions::CASE_SENSITIVE,
                    search_bar.is_contains_uppercase(&search),
                );
            } else {
                // Fallback: no explicit i/I flags and smartcase disabled;
                // use global editor.search.case_sensitive.
                options.set(
                    SearchOptions::CASE_SENSITIVE,
                    EditorSettings::get_global(cx).search.case_sensitive,
                )
            }

            // gdefault inverts the behavior of the 'g' flag.
            let replace_all = VimSettings::get_global(cx).gdefault != replacement.flag_g;
            if !replace_all {
                options.set(SearchOptions::ONE_MATCH_PER_LINE, true);
            }

            search_bar.set_replacement(Some(&replacement.replacement), cx);
            if replacement.flag_c {
                search_bar.focus_replace(window, cx);
            }
            Some(search_bar.search(&search, Some(options), true, window, cx))
        });
        if replacement.flag_n {
            self.move_cursor(
                Motion::StartOfLine {
                    display_lines: false,
                },
                None,
                window,
                cx,
            );
            return;
        }
        let Some(search) = search else { return };
        let search_bar = search_bar.downgrade();
        cx.spawn_in(window, async move |vim, cx| {
            search.await?;
            search_bar.update_in(cx, |search_bar, window, cx| {
                if replacement.flag_c {
                    search_bar.select_first_match(window, cx);
                    return;
                }
                search_bar.select_last_match(window, cx);
                search_bar.replace_all(&Default::default(), window, cx);
                editor.update(cx, |editor, cx| editor.clear_search_within_ranges(cx));
                let _ = search_bar.search(&search_bar.query(cx), None, false, window, cx);
                vim.update(cx, |vim, cx| {
                    vim.move_cursor(
                        Motion::StartOfLine {
                            display_lines: false,
                        },
                        None,
                        window,
                        cx,
                    )
                })
                .ok();

                // Disable the `ONE_MATCH_PER_LINE` search option when finished, as
                // this is not properly supported outside of vim mode, and
                // not disabling it makes the "Replace All Matches" button
                // actually replace only the first match on each line.
                options.set(SearchOptions::ONE_MATCH_PER_LINE, false);
                search_bar.set_search_options(options, cx);
            })
        })
        .detach_and_log_err(cx);
    }
}

impl Replacement {
    // convert a vim query into something more usable by zed.
    // we don't attempt to fully convert between the two regex syntaxes,
    // but we do flip \( and \) to ( and ) (and vice-versa) in the pattern,
    // convert \+, \{ and \} to +, { and } in the pattern,
    // convert \0..\9 to $0..$9 in the replacement so that common idioms work,
    // and escape literal `$` to `$$` in the replacement so vim's literal `$`
    // is not interpreted as a Rust regex capture-group reference.
    pub(crate) fn parse(mut chars: Peekable<Chars>) -> Option<Replacement> {
        let delimiter = chars
            .next()
            .filter(|c| !c.is_alphanumeric() && *c != '"' && *c != '|' && *c != '\'')?;

        let mut search = String::new();
        let mut replacement = String::new();
        let mut flags = String::new();

        let mut buffer = &mut search;

        let mut escaped = false;
        // 0 - parsing search
        // 1 - parsing replacement
        // 2 - parsing flags
        let mut phase = 0;

        for c in chars {
            if escaped {
                escaped = false;
                if phase == 1 && c.is_ascii_digit() {
                    buffer.push('$')
                } else if phase == 1 && c == '$' {
                    // Second '$' escapes by fallthrough
                    buffer.push('$')
                // Vim's default regex syntax escapes grouping and repetition operators,
                // while Zed's regex syntax uses them unescaped.
                } else if phase == 0 && matches!(c, '(' | ')' | '+' | '{' | '}') {
                } else if c != delimiter {
                    buffer.push('\\')
                }
                buffer.push(c)
            } else if c == '\\' {
                escaped = true;
            } else if c == delimiter {
                if phase == 0 {
                    buffer = &mut replacement;
                    phase = 1;
                } else if phase == 1 {
                    buffer = &mut flags;
                    phase = 2;
                } else {
                    break;
                }
            } else {
                // escape unescaped parens
                if phase == 0 && (c == '(' || c == ')') {
                    buffer.push('\\')
                } else if phase == 1 && c == '$' {
                    // '$' is not special in the replacement clause,
                    // so we also escape here.
                    buffer.push('$')
                }
                buffer.push(c)
            }
        }

        let mut replacement = Replacement {
            search,
            replacement,
            case_sensitive: None,
            flag_g: false,
            flag_n: false,
            flag_c: false,
        };

        for c in flags.chars() {
            match c {
                'g' => replacement.flag_g = !replacement.flag_g,
                'n' => replacement.flag_n = true,
                'c' => replacement.flag_c = true,
                'i' => replacement.case_sensitive = Some(false),
                'I' => replacement.case_sensitive = Some(true),
                _ => {}
            }
        }

        Some(replacement)
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use crate::{
        state::Mode,
        test::{NeovimBackedTestContext, VimTestContext},
    };
    use editor::{DisplayPoint, Editor, HighlightKey, MultiBufferOffset, display_map::DisplayRow};
    use gpui::{
        App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
        IntoElement, Render, Window,
    };

    use indoc::indoc;
    use itertools::Itertools;
    use search::BufferSearchBar;
    use settings::SettingsStore;
    use workspace::{ModalView, ToolbarItemView as _};

    #[test]
    fn test_replacement_parse_escaped_dollar() {
        let parsed = super::Replacement::parse(r"/\$test/\$rest/g".chars().peekable())
            .expect("parse should succeed");

        assert_eq!(parsed.search, r"\$test");
        assert_eq!(parsed.replacement, "$$rest");
        assert!(parsed.flag_g);
    }

    #[gpui::test]
    async fn test_replace_repetition_operators(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        cx.set_shared_state("ˇA12345B\nA123B\nAB").await;

        cx.simulate_shared_keystrokes(&r":%s/A\([0-9]\{3\}\)B/\1/g".chars().join(" "))
            .await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq("A12345B\nˇ123\nAB");

        cx.simulate_shared_keystrokes(&r":%s/A\([0-9]\+\)B/\1/g".chars().join(" "))
            .await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq("ˇ12345\n123\nAB");

        cx.simulate_shared_keystrokes(&r":%s/A\([0-9]*\)B/\1/g".chars().join(" "))
            .await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq("12345\n123\nˇ");
    }

    #[gpui::test]
    async fn test_move_to_next(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state("ˇhi\nhigh\nhi\n", Mode::Normal);

        cx.simulate_keystrokes("*");
        cx.run_until_parked();
        cx.assert_state("hi\nhigh\nˇhi\n", Mode::Normal);

        cx.simulate_keystrokes("*");
        cx.run_until_parked();
        cx.assert_state("ˇhi\nhigh\nhi\n", Mode::Normal);

        cx.simulate_keystrokes("#");
        cx.run_until_parked();
        cx.assert_state("hi\nhigh\nˇhi\n", Mode::Normal);

        cx.simulate_keystrokes("#");
        cx.run_until_parked();
        cx.assert_state("ˇhi\nhigh\nhi\n", Mode::Normal);

        cx.simulate_keystrokes("2 *");
        cx.run_until_parked();
        cx.assert_state("ˇhi\nhigh\nhi\n", Mode::Normal);

        cx.simulate_keystrokes("g *");
        cx.run_until_parked();
        cx.assert_state("hi\nˇhigh\nhi\n", Mode::Normal);

        cx.simulate_keystrokes("n");
        cx.assert_state("hi\nhigh\nˇhi\n", Mode::Normal);

        cx.simulate_keystrokes("g #");
        cx.run_until_parked();
        cx.assert_state("hi\nˇhigh\nhi\n", Mode::Normal);
    }

    #[gpui::test]
    async fn test_move_to_next_with_no_search_wrap(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |s| s.editor.search_wrap = Some(false));
        });

        cx.set_state("ˇhi\nhigh\nhi\n", Mode::Normal);

        cx.simulate_keystrokes("*");
        cx.run_until_parked();
        cx.assert_state("hi\nhigh\nˇhi\n", Mode::Normal);

        cx.simulate_keystrokes("*");
        cx.run_until_parked();
        cx.assert_state("hi\nhigh\nˇhi\n", Mode::Normal);

        cx.simulate_keystrokes("#");
        cx.run_until_parked();
        cx.assert_state("ˇhi\nhigh\nhi\n", Mode::Normal);

        cx.simulate_keystrokes("3 *");
        cx.run_until_parked();
        cx.assert_state("ˇhi\nhigh\nhi\n", Mode::Normal);

        cx.simulate_keystrokes("g *");
        cx.run_until_parked();
        cx.assert_state("hi\nˇhigh\nhi\n", Mode::Normal);

        cx.simulate_keystrokes("n");
        cx.assert_state("hi\nhigh\nˇhi\n", Mode::Normal);

        cx.simulate_keystrokes("g #");
        cx.run_until_parked();
        cx.assert_state("hi\nˇhigh\nhi\n", Mode::Normal);
    }

    #[gpui::test]
    async fn test_search(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;

        cx.set_state("aa\nbˇb\ncc\ncc\ncc\n", Mode::Normal);
        cx.simulate_keystrokes("/ c c");

        let search_bar = cx.workspace(|workspace, _, cx| {
            workspace
                .active_pane()
                .read(cx)
                .toolbar()
                .read(cx)
                .item_of_type::<BufferSearchBar>()
                .expect("Buffer search bar should be deployed")
        });

        cx.update_entity(search_bar, |bar, _window, cx| {
            assert_eq!(bar.query(cx), "cc");
        });

        cx.run_until_parked();

        cx.update_editor(|editor, window, cx| {
            let highlights = editor.all_text_background_highlights(window, cx);
            assert_eq!(3, highlights.len());
            assert_eq!(
                DisplayPoint::new(DisplayRow(2), 0)..DisplayPoint::new(DisplayRow(2), 2),
                highlights[0].0
            )
        });

        cx.simulate_keystrokes("enter");
        cx.assert_state("aa\nbb\nˇcc\ncc\ncc\n", Mode::Normal);

        // n to go to next/N to go to previous
        cx.simulate_keystrokes("n");
        cx.assert_state("aa\nbb\ncc\nˇcc\ncc\n", Mode::Normal);
        cx.simulate_keystrokes("shift-n");
        cx.assert_state("aa\nbb\nˇcc\ncc\ncc\n", Mode::Normal);

        // ?<enter> to go to previous
        cx.simulate_keystrokes("? enter");
        cx.assert_state("aa\nbb\ncc\ncc\nˇcc\n", Mode::Normal);
        cx.simulate_keystrokes("? enter");
        cx.assert_state("aa\nbb\ncc\nˇcc\ncc\n", Mode::Normal);

        // /<enter> to go to next
        cx.simulate_keystrokes("/ enter");
        cx.assert_state("aa\nbb\ncc\ncc\nˇcc\n", Mode::Normal);

        // ?{search}<enter> to search backwards
        cx.simulate_keystrokes("? b enter");
        cx.assert_state("aa\nbˇb\ncc\ncc\ncc\n", Mode::Normal);

        // works with counts
        cx.simulate_keystrokes("4 / c");
        cx.simulate_keystrokes("enter");
        cx.assert_state("aa\nbb\ncc\ncˇc\ncc\n", Mode::Normal);

        // check that searching resumes from cursor, not previous match
        cx.set_state("ˇaa\nbb\ndd\ncc\nbb\n", Mode::Normal);
        cx.simulate_keystrokes("/ d");
        cx.simulate_keystrokes("enter");
        cx.assert_state("aa\nbb\nˇdd\ncc\nbb\n", Mode::Normal);
        cx.update_editor(|editor, window, cx| {
            editor.move_to_beginning(&Default::default(), window, cx)
        });
        cx.assert_state("ˇaa\nbb\ndd\ncc\nbb\n", Mode::Normal);
        cx.simulate_keystrokes("/ b");
        cx.simulate_keystrokes("enter");
        cx.assert_state("aa\nˇbb\ndd\ncc\nbb\n", Mode::Normal);

        // check that searching switches to normal mode if in visual mode
        cx.set_state("ˇone two one", Mode::Normal);
        cx.simulate_keystrokes("v l l");
        cx.assert_editor_state("«oneˇ» two one");
        cx.simulate_keystrokes("*");
        cx.assert_state("one two ˇone", Mode::Normal);

        // check that a backward search after last match works correctly
        cx.set_state("aa\naa\nbbˇ", Mode::Normal);
        cx.simulate_keystrokes("? a a");
        cx.simulate_keystrokes("enter");
        cx.assert_state("aa\nˇaa\nbb", Mode::Normal);

        // check that searching with unable search wrap
        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |s| s.editor.search_wrap = Some(false));
        });
        cx.set_state("aa\nbˇb\ncc\ncc\ncc\n", Mode::Normal);
        cx.simulate_keystrokes("/ c c enter");

        cx.assert_state("aa\nbb\nˇcc\ncc\ncc\n", Mode::Normal);

        // n to go to next/N to go to previous
        cx.simulate_keystrokes("n");
        cx.assert_state("aa\nbb\ncc\nˇcc\ncc\n", Mode::Normal);
        cx.simulate_keystrokes("shift-n");
        cx.assert_state("aa\nbb\nˇcc\ncc\ncc\n", Mode::Normal);

        // ?<enter> to go to previous
        cx.simulate_keystrokes("? enter");
        cx.assert_state("aa\nbb\nˇcc\ncc\ncc\n", Mode::Normal);
        cx.simulate_keystrokes("? enter");
        cx.assert_state("aa\nbb\nˇcc\ncc\ncc\n", Mode::Normal);
    }

    #[gpui::test]
    async fn test_non_vim_search(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, false).await;
        cx.cx.set_state("ˇone one one one");
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-f");
        cx.run_until_parked();

        cx.assert_editor_state("«oneˇ» one one one");
        cx.simulate_keystrokes("enter");
        cx.assert_editor_state("one «oneˇ» one one");
        cx.simulate_keystrokes("shift-enter");
        cx.assert_editor_state("«oneˇ» one one one");
    }

    #[gpui::test]
    async fn test_non_vim_search_in_vim_mode(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.cx.set_state("ˇone one one one");
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-f");
        cx.run_until_parked();

        cx.assert_state("«oneˇ» one one one", Mode::Visual);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.assert_state("one «oneˇ» one one", Mode::Visual);
        cx.simulate_keystrokes("shift-enter");
        cx.run_until_parked();
        cx.assert_state("«oneˇ» one one one", Mode::Visual);

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.assert_state("«oneˇ» one one one", Mode::Visual);
    }

    #[gpui::test]
    async fn test_non_vim_search_in_vim_insert_mode(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state("ˇone one one one", Mode::Insert);
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-f");
        cx.run_until_parked();

        cx.assert_state("«oneˇ» one one one", Mode::Insert);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.assert_state("one «oneˇ» one one", Mode::Insert);

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.assert_state("one «oneˇ» one one", Mode::Insert);
    }

    #[gpui::test]
    async fn test_n_after_cmd_f_search(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state("ˇone two one two one", Mode::Normal);
        cx.run_until_parked();

        // Use cmd+f to search (non-vim style)
        cx.simulate_keystrokes("cmd-f");
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        // Now use n to go to next match — should move cursor, not create selection
        cx.simulate_keystrokes("n");
        cx.run_until_parked();
        cx.assert_state("one two ˇone two one", Mode::Normal);

        cx.simulate_keystrokes("n");
        cx.run_until_parked();
        cx.assert_state("one two one two ˇone", Mode::Normal);
    }

    #[gpui::test]
    async fn test_star_after_cmd_f_search(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state("ˇone two one two one", Mode::Normal);
        cx.run_until_parked();

        // Use cmd+f to search (non-vim style)
        cx.simulate_keystrokes("cmd-f");
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        // Now use * to search under cursor — should move cursor, not create selection
        cx.simulate_keystrokes("*");
        cx.run_until_parked();
        cx.assert_state("one two ˇone two one", Mode::Normal);
    }

    #[gpui::test]
    async fn test_search_submit_without_vim_editor(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        let editor = cx.workspace(|workspace, window, cx| {
            let editor = cx.new(|cx| Editor::single_line(window, cx));
            editor.update(cx, |editor, cx| editor.set_text("one one one", window, cx));
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
            editor
        });
        cx.dispatch_action(zed_actions::buffer_search::Deploy::find());
        cx.simulate_keystrokes("o n e");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let selection = cx.update_entity(editor, |editor, _, cx| {
            editor
                .selections
                .newest::<MultiBufferOffset>(&editor.display_snapshot(cx))
                .range()
        });
        assert_eq!(selection, MultiBufferOffset(0)..MultiBufferOffset(3));
    }

    #[gpui::test]
    async fn test_search_submit_outside_pane(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        let editor = cx.workspace(|workspace, window, cx| {
            let editor = cx.new(|cx| Editor::single_line(window, cx));
            editor.update(cx, |editor, cx| editor.set_text("one one one", window, cx));
            let search_bar = cx.new(|cx| {
                let mut search_bar = BufferSearchBar::new(None, window, cx);
                search_bar.set_active_pane_item(Some(&editor), window, cx);
                search_bar.show(window, cx);
                search_bar
            });
            workspace.toggle_modal(window, cx, |_, _| SearchBarModal(search_bar));
            editor
        });
        cx.simulate_keystrokes("o n e");
        cx.simulate_keystrokes("enter");
        let selection = cx.update_entity(editor, |editor, _, cx| {
            editor
                .selections
                .newest::<MultiBufferOffset>(&editor.display_snapshot(cx))
                .range()
        });
        assert_eq!(selection, MultiBufferOffset(0)..MultiBufferOffset(3));
    }

    #[gpui::test]
    async fn test_visual_star_hash(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        cx.set_shared_state("ˇa.c. abcd a.c. abcd").await;
        cx.simulate_shared_keystrokes("v 3 l *").await;
        cx.shared_state().await.assert_eq("a.c. abcd ˇa.c. abcd");

        cx.set_shared_state("foo ˇbar\nbaz\nfoo bar").await;
        cx.simulate_shared_keystrokes("shift-v *").await;
        cx.shared_state().await.assert_eq("foo bar\nbaz\nˇfoo bar");
    }

    #[gpui::test]
    async fn test_star_hash_under_cursor(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        // Inside word.
        cx.set_shared_state("lˇet x let").await;
        cx.simulate_shared_keystrokes("*").await;
        cx.shared_state().await.assert_eq("let x ˇlet");

        // Word to the right.
        cx.set_shared_state("ˇlet x let").await;
        cx.simulate_shared_keystrokes("*").await;
        cx.shared_state().await.assert_eq("let x ˇlet");
        cx.set_shared_state("ˇ let x let").await;
        cx.simulate_shared_keystrokes("*").await;
        cx.shared_state().await.assert_eq(" let x ˇlet");

        // Prioritize word over punctuation.
        cx.set_shared_state("(ˇ[ tmp ([tmp").await;
        cx.simulate_shared_keystrokes("*").await;
        cx.shared_state().await.assert_eq("([ tmp ([ˇtmp");

        // Use punctuation if no word to the right.
        cx.set_shared_state("tmp(ˇ[ ([").await;
        cx.simulate_shared_keystrokes("*").await;
        cx.shared_state().await.assert_eq("tmp([ ˇ([");
        cx.assert_editor_background_highlights(
            HighlightKey::BufferSearchHighlights,
            "tmp«([» «([»",
        );

        cx.set_shared_state("tmpˇ([ ([").await;
        cx.simulate_shared_keystrokes("*").await;
        cx.shared_state().await.assert_eq("tmp([ ˇ([");

        // Assert `#` moves to the previous match.
        cx.set_shared_state("tmp([ ˇ([").await;
        cx.simulate_shared_keystrokes("#").await;
        cx.shared_state().await.assert_eq("tmpˇ([ ([");
        cx.assert_editor_background_highlights(
            HighlightKey::BufferSearchHighlights,
            "tmp«([» «([»",
        );

        // Count with both `*` and `#`.
        cx.set_shared_state("tmp([ ˇ([ ([ ([").await;
        cx.simulate_shared_keystrokes("2 *").await;
        cx.shared_state().await.assert_eq("tmp([ ([ ([ ˇ([");
        cx.simulate_shared_keystrokes("2 #").await;
        cx.shared_state().await.assert_eq("tmp([ ˇ([ ([ ([");
        cx.assert_editor_background_highlights(
            HighlightKey::BufferSearchHighlights,
            "tmp«([» «([» «([» «([»",
        );

        // Both `*` and `#` with `g` modifier.
        cx.set_shared_state("ˇhi highlight hi").await;
        cx.simulate_shared_keystrokes("*").await;
        cx.shared_state().await.assert_eq("hi highlight ˇhi");
        cx.simulate_shared_keystrokes("#").await;
        cx.shared_state().await.assert_eq("ˇhi highlight hi");
        cx.simulate_shared_keystrokes("g *").await;
        cx.shared_state().await.assert_eq("hi ˇhighlight hi");
        cx.set_shared_state("hi highlight ˇhi").await;
        cx.simulate_shared_keystrokes("g #").await;
        cx.shared_state().await.assert_eq("hi ˇhighlight hi");
        cx.assert_editor_background_highlights(
            HighlightKey::BufferSearchHighlights,
            "«hi» «hi»ghlight «hi»",
        );
    }

    #[gpui::test]
    async fn test_d_search(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        cx.set_shared_state("ˇa.c. abcd a.c. abcd").await;
        cx.simulate_shared_keystrokes("d / c d").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq("ˇcd a.c. abcd");
    }

    #[gpui::test]
    async fn test_backwards_n(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        cx.set_shared_state("ˇa b a b a b a").await;
        cx.simulate_shared_keystrokes("*").await;
        cx.simulate_shared_keystrokes("n").await;
        cx.shared_state().await.assert_eq("a b a b ˇa b a");
        cx.simulate_shared_keystrokes("#").await;
        cx.shared_state().await.assert_eq("a b ˇa b a b a");
        cx.simulate_shared_keystrokes("n").await;
        cx.shared_state().await.assert_eq("ˇa b a b a b a");
    }

    #[gpui::test]
    async fn test_v_search(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        cx.set_shared_state("ˇa.c. abcd a.c. abcd").await;
        cx.simulate_shared_keystrokes("v / c d").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq("«a.c. abcˇ»d a.c. abcd");

        cx.set_shared_state("a a aˇ a a a").await;
        cx.simulate_shared_keystrokes("v / a").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq("a a a« aˇ» a a");
        cx.simulate_shared_keystrokes("/ enter").await;
        cx.shared_state().await.assert_eq("a a a« a aˇ» a");
        cx.simulate_shared_keystrokes("? enter").await;
        cx.shared_state().await.assert_eq("a a a« aˇ» a a");
        cx.simulate_shared_keystrokes("? enter").await;
        cx.shared_state().await.assert_eq("a a «ˇa »a a a");
        cx.simulate_shared_keystrokes("/ enter").await;
        cx.shared_state().await.assert_eq("a a a« aˇ» a a");
        cx.simulate_shared_keystrokes("/ enter").await;
        cx.shared_state().await.assert_eq("a a a« a aˇ» a");
    }

    #[gpui::test]
    async fn test_v_search_aa(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        cx.set_shared_state("ˇaa aa").await;
        cx.simulate_shared_keystrokes("v / a a").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq("«aa aˇ»a");
    }

    #[gpui::test]
    async fn test_visual_block_search(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        cx.set_shared_state(indoc! {
            "ˇone two
             three four
             five six
             "
        })
        .await;
        cx.simulate_shared_keystrokes("ctrl-v j / f").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "«one twoˇ»
             «three fˇ»our
             five six
             "
        });
    }

    #[gpui::test]
    async fn test_replace_with_range_at_start(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        cx.set_shared_state(indoc! {
            "ˇa
            a
            a
            a
            a
            a
            a
             "
        })
        .await;
        cx.simulate_shared_keystrokes(": 2 , 5 s / ^ / b").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "a
            ba
            ba
            ba
            ˇba
            a
            a
             "
        });

        cx.simulate_shared_keystrokes("/ a").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "a
                ba
                ba
                ba
                bˇa
                a
                a
                 "
        });
    }

    #[gpui::test]
    async fn test_search_skipping(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;
        cx.set_shared_state(indoc! {
            "ˇaa aa aa"
        })
        .await;

        cx.simulate_shared_keystrokes("/ a a").await;
        cx.simulate_shared_keystrokes("enter").await;

        cx.shared_state().await.assert_eq(indoc! {
            "aa ˇaa aa"
        });

        cx.simulate_shared_keystrokes("left / a a").await;
        cx.simulate_shared_keystrokes("enter").await;

        cx.shared_state().await.assert_eq(indoc! {
            "aa ˇaa aa"
        });
    }

    #[gpui::test]
    async fn test_replace_n(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;
        cx.set_shared_state(indoc! {
            "ˇaa
            bb
            aa"
        })
        .await;

        cx.simulate_shared_keystrokes(": s / b b / d d / n").await;
        cx.simulate_shared_keystrokes("enter").await;

        cx.shared_state().await.assert_eq(indoc! {
            "ˇaa
            bb
            aa"
        });

        let search_bar = cx.update_workspace(|workspace, _, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.toolbar()
                    .read(cx)
                    .item_of_type::<BufferSearchBar>()
                    .unwrap()
            })
        });
        cx.update_entity(search_bar, |search_bar, _, cx| {
            assert!(!search_bar.is_dismissed());
            assert_eq!(search_bar.query(cx), "bb".to_string());
            assert_eq!(search_bar.replacement(cx), "dd".to_string());
        })
    }

    #[gpui::test]
    async fn test_replace_literal_dollar(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;
        cx.set_shared_state(indoc! {
            "ˇBase=hello
            echo $Base"
        })
        .await;

        cx.simulate_shared_keystrokes(
            ": % s / \\ $ shift-b a s e / \\ $ shift-b a s e shift-n e w / g",
        )
        .await;
        cx.simulate_shared_keystrokes("enter").await;

        cx.shared_state().await.assert_eq(indoc! {
            "Base=hello
            ˇecho $BaseNew"
        });
    }

    #[gpui::test]
    async fn test_replace_g(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;
        cx.set_shared_state(indoc! {
            "ˇaa aa aa aa
            aa
            aa"
        })
        .await;

        cx.simulate_shared_keystrokes(": s / a a / b b").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "ˇbb aa aa aa
            aa
            aa"
        });
        cx.simulate_shared_keystrokes(": s / a a / b b / g").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "ˇbb bb bb bb
            aa
            aa"
        });
    }

    #[gpui::test]
    async fn test_replace_without_g_after_first_line(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state(
            indoc! {
                "x
                ˇaaaa"
            },
            Mode::Normal,
        );

        cx.simulate_keystrokes(": s / a / b");
        cx.simulate_keystrokes("enter");

        cx.assert_state(
            indoc! {
                "x
                ˇbaaa"
            },
            Mode::Normal,
        );
    }

    #[gpui::test]
    async fn test_replace_with_lookaround_across_lines(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state("ˇfoo:\nbar\nbar\nfoo:\nbar", Mode::Normal);

        cx.simulate_keystrokes(&r":%s/\(?<=foo:\n\)bar/baz/g".chars().join(" "));
        cx.simulate_keystrokes("enter");

        cx.assert_state("foo:\nbaz\nbar\nfoo:\nˇbaz", Mode::Normal);
    }

    #[gpui::test]
    async fn test_replace_gdefault(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        // Set the `gdefault` option in both Zed and Neovim.
        cx.simulate_shared_keystrokes(": s e t space g d e f a u l t")
            .await;
        cx.simulate_shared_keystrokes("enter").await;

        cx.set_shared_state(indoc! {
            "ˇaa aa aa aa
                aa
                aa"
        })
        .await;

        // With gdefault on, :s/// replaces all matches (like :s///g normally).
        cx.simulate_shared_keystrokes(": s / a a / b b").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "ˇbb bb bb bb
                aa
                aa"
        });

        // With gdefault on, :s///g replaces only the first match.
        cx.simulate_shared_keystrokes(": s / b b / c c / g").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "ˇcc bb bb bb
                aa
                aa"
        });

        // Each successive `/g` flag should invert the one before it.
        cx.simulate_shared_keystrokes(": s / b b / d d / g g").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "ˇcc dd dd dd
                aa
                aa"
        });

        cx.simulate_shared_keystrokes(": s / c c / e e / g g g")
            .await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "ˇee dd dd dd
                aa
                aa"
        });
    }

    #[gpui::test]
    async fn test_replace_c(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state(
            indoc! {
                "ˇaa
            aa
            aa"
            },
            Mode::Normal,
        );

        cx.simulate_keystrokes("v j : s / a a / d d / c");
        cx.simulate_keystrokes("enter");

        cx.assert_state(
            indoc! {
                "ˇaa
            aa
            aa"
            },
            Mode::Normal,
        );

        cx.simulate_keystrokes("enter");

        cx.assert_state(
            indoc! {
                "dd
            ˇaa
            aa"
            },
            Mode::Normal,
        );

        cx.simulate_keystrokes("enter");
        cx.assert_state(
            indoc! {
                "dd
            ddˇ
            aa"
            },
            Mode::Normal,
        );
        cx.simulate_keystrokes("enter");
        cx.assert_state(
            indoc! {
                "dd
            ddˇ
            aa"
            },
            Mode::Normal,
        );
    }

    #[gpui::test]
    async fn test_replace_with_range(cx: &mut gpui::TestAppContext) {
        let mut cx = NeovimBackedTestContext::new(cx).await;

        cx.set_shared_state(indoc! {
            "ˇa
            a
            a
            a
            a
            a
            a
             "
        })
        .await;
        cx.simulate_shared_keystrokes(": 2 , 5 s / a / b").await;
        cx.simulate_shared_keystrokes("enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "a
            b
            b
            b
            ˇb
            a
            a
             "
        });
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();

        cx.simulate_shared_keystrokes("/ a enter").await;
        cx.shared_state().await.assert_eq(indoc! {
            "a
                b
                b
                b
                b
                ˇa
                a
                 "
        });
    }

    #[gpui::test]
    async fn test_search_dismiss_restores_cursor(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state("ˇhello world\nfoo bar\nhello again\n", Mode::Normal);

        // Move cursor to line 2
        cx.simulate_keystrokes("j");
        cx.run_until_parked();
        cx.assert_state("hello world\nˇfoo bar\nhello again\n", Mode::Normal);

        // Open search
        cx.simulate_keystrokes("/");
        cx.run_until_parked();

        // Dismiss search with Escape - cursor should return to line 2
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        // Cursor should be restored to line 2 where it was when search was opened
        cx.assert_state("hello world\nˇfoo bar\nhello again\n", Mode::Normal);
    }

    #[gpui::test]
    async fn test_search_dismiss_restores_cursor_no_matches(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state("ˇapple\nbanana\ncherry\n", Mode::Normal);

        // Move cursor to line 2
        cx.simulate_keystrokes("j");
        cx.run_until_parked();
        cx.assert_state("apple\nˇbanana\ncherry\n", Mode::Normal);

        // Open search and type query for something that doesn't exist
        cx.simulate_keystrokes("/ n o n e x i s t e n t");
        cx.run_until_parked();

        // Dismiss search with Escape - cursor should still be at original position
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.assert_state("apple\nˇbanana\ncherry\n", Mode::Normal);
    }

    #[gpui::test]
    async fn test_search_dismiss_after_editor_focus_does_not_restore(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut cx = VimTestContext::new(cx, true).await;
        cx.set_state("ˇhello world\nfoo bar\nhello again\n", Mode::Normal);

        // Move cursor to line 2
        cx.simulate_keystrokes("j");
        cx.run_until_parked();
        cx.assert_state("hello world\nˇfoo bar\nhello again\n", Mode::Normal);

        // Open search and type a query that matches line 3
        cx.simulate_keystrokes("/ a g a i n");
        cx.run_until_parked();

        // Simulate the editor gaining focus while search is still open
        // This represents the user clicking in the editor
        cx.update_editor(|_, window, cx| cx.focus_self(window));
        cx.run_until_parked();

        // Now dismiss the search bar directly
        cx.workspace(|workspace, window, cx| {
            let pane = workspace.active_pane().read(cx);
            if let Some(search_bar) = pane
                .toolbar()
                .read(cx)
                .item_of_type::<search::BufferSearchBar>()
            {
                search_bar.update(cx, |bar, cx| {
                    bar.dismiss(&search::buffer_search::Dismiss, window, cx)
                });
            }
        });
        cx.run_until_parked();

        // Cursor should NOT be restored to line 2 (row 1) where search was opened.
        // Since the user "clicked" in the editor (by focusing it), prior_selections
        // was cleared, so dismiss should not restore the cursor.
        // The cursor should be at the match location on line 3 (row 2).
        cx.assert_state("hello world\nfoo bar\nhello ˇagain\n", Mode::Normal);
    }

    #[gpui::test]
    async fn test_vim_search_respects_search_settings(cx: &mut gpui::TestAppContext) {
        let mut cx = VimTestContext::new(cx, true).await;

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.vim.get_or_insert_default().use_regex_search = Some(false);
            });
        });

        cx.set_state("ˇcontent", Mode::Normal);
        cx.simulate_keystrokes("/");
        cx.run_until_parked();

        // Verify search options are set from settings
        let search_bar = cx.workspace(|workspace, _, cx| {
            workspace
                .active_pane()
                .read(cx)
                .toolbar()
                .read(cx)
                .item_of_type::<BufferSearchBar>()
                .expect("Buffer search bar should be active")
        });

        cx.update_entity(search_bar, |bar, _window, _cx| {
            assert!(
                !bar.has_search_option(search::SearchOptions::REGEX),
                "Vim search open without regex mode"
            );
        });

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        cx.update_global(|store: &mut SettingsStore, cx| {
            store.update_user_settings(cx, |settings| {
                settings.vim.get_or_insert_default().use_regex_search = Some(true);
            });
        });

        cx.simulate_keystrokes("/");
        cx.run_until_parked();

        let search_bar = cx.workspace(|workspace, _, cx| {
            workspace
                .active_pane()
                .read(cx)
                .toolbar()
                .read(cx)
                .item_of_type::<BufferSearchBar>()
                .expect("Buffer search bar should be active")
        });

        cx.update_entity(search_bar, |bar, _window, _cx| {
            assert!(
                bar.has_search_option(search::SearchOptions::REGEX),
                "Vim search opens with regex mode"
            );
        });
    }

    struct SearchBarModal(Entity<BufferSearchBar>);

    impl EventEmitter<DismissEvent> for SearchBarModal {}

    impl ModalView for SearchBarModal {}

    impl Focusable for SearchBarModal {
        fn focus_handle(&self, cx: &App) -> FocusHandle {
            self.0.focus_handle(cx)
        }
    }

    impl Render for SearchBarModal {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.0.clone()
        }
    }
}
